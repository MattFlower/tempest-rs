//! Reading an Antigravity transcript (`transcript_full.jsonl` or
//! `transcript.jsonl`) into an [`Accumulator`].

use std::borrow::Cow;
use std::path::Path;

use serde_json::{Map, Value, json};

use super::accumulator::{Accumulator, ContextKey, as_object, length};

const PATH_KEYS: [&str; 7] =
    ["Path", "TargetFile", "AbsolutePath", "FilePath", "File", "path", "file_path"];
const CONTENT_KEYS: [&str; 3] = ["Content", "CodeContent", "content"];
const OLD_KEYS: [&str; 5] = ["Target", "TargetContent", "OldString", "OldContent", "old_string"];
const NEW_KEYS: [&str; 5] =
    ["Replacement", "ReplacementContent", "NewString", "NewContent", "new_string"];

/// Whether `path` points to Antigravity's shortened `transcript.jsonl`, whose
/// `tool_calls[*].args` object stores each value as JSON-encoded text rather
/// than native JSON values (as `transcript_full.jsonl` does).
pub fn is_truncated_transcript(path: &str) -> bool {
    Path::new(path).file_name().and_then(|name| name.to_str()) == Some("transcript.jsonl")
}

fn number(value: Option<&Value>) -> u64 {
    value.and_then(Value::as_f64).filter(|n| n.is_finite() && *n > 0.0).map_or(0, |n| n as u64)
}

fn first_string<'a>(args: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| args.get(*key)?.as_str().filter(|text| !text.is_empty()))
}

/// Decode tool call arguments. For `transcript_full.jsonl` (`encoded_args == false`),
/// object arguments are kept verbatim as native JSON values so strings like `"123"`
/// are never re-parsed into numbers. For `transcript.jsonl` (`encoded_args == true`),
/// each string value in an object is decoded once from JSON.
fn decode_args(raw: Option<&Value>, encoded_args: bool) -> Map<String, Value> {
    match raw {
        Some(Value::Object(object)) if encoded_args => object
            .iter()
            .map(|(key, value)| {
                let decoded = value
                    .as_str()
                    .and_then(|inner| serde_json::from_str::<Value>(inner).ok())
                    .unwrap_or_else(|| value.clone());
                (key.clone(), decoded)
            })
            .collect(),
        other => crate::antigravity::parse_tool_args(other),
    }
}

/// Take in one step of an Antigravity full JSONL transcript (`transcript_full.jsonl`).
pub fn ingest(acc: &mut Accumulator, record: &Value) {
    ingest_with_encoded_args(acc, record, false);
}

/// Take in one step of an Antigravity JSONL transcript, setting `encoded_args`
/// to `true` when reading `transcript.jsonl`.
pub fn ingest_with_encoded_args(acc: &mut Accumulator, record: &Value, encoded_args: bool) {
    let Some(object) = record.as_object() else {
        return;
    };
    let step_type = object.get("type").and_then(Value::as_str);
    let timestamp = object.get("created_at").and_then(Value::as_str).filter(|t| !t.is_empty());
    match step_type {
        Some("USER_INPUT") => {
            acc.clear_antigravity_pending();
            if let Some(raw) = object.get("content").and_then(Value::as_str) {
                let text = crate::antigravity::user_request(raw);
                if !text.is_empty() {
                    acc.add_chars(ContextKey::User, length(&text));
                    acc.turns += 1;
                }
            }
        }
        Some("PLANNER_RESPONSE") => {
            acc.clear_antigravity_pending();
            planner_response(acc, object, timestamp, encoded_args);
        }
        Some("GENERIC") => {
            generic_result(acc, object);
        }
        Some("SYSTEM_MESSAGE") => {
            acc.clear_antigravity_pending();
            system_message(acc, object);
        }
        _ => {
            acc.clear_antigravity_pending();
        }
    }
}

fn planner_response(
    acc: &mut Accumulator,
    object: &Map<String, Value>,
    timestamp: Option<&str>,
    encoded_args: bool,
) {
    if let Some(model) =
        object.get("model").and_then(Value::as_str).filter(|model| !model.is_empty())
    {
        acc.model = Some(model.to_owned());
    }
    let used = ["input_tokens", "cache_read_tokens", "output_tokens"]
        .iter()
        .map(|key| number(object.get(*key)))
        .fold(0, u64::saturating_add);
    if used > 0 {
        acc.used_tokens = Some(used);
    }
    if let Some(text) = object.get("content").and_then(Value::as_str) {
        acc.add_chars(ContextKey::Assistant, length(text));
    }
    if let Some(thinking) = object.get("thinking").and_then(Value::as_str) {
        acc.add_chars(ContextKey::Assistant, length(thinking));
    }
    let Some(calls) = object.get("tool_calls").and_then(Value::as_array) else {
        return;
    };
    let planner_step = object.get("step_index").and_then(Value::as_u64);
    for (idx, call) in calls.iter().enumerate() {
        let Some(call_obj) = call.as_object() else {
            continue;
        };
        let Some(raw_name) =
            call_obj.get("name").and_then(Value::as_str).filter(|name| !name.is_empty())
        else {
            continue;
        };
        let args = decode_args(call_obj.get("args"), encoded_args);
        let is_run_command = raw_name == "run_command";
        let status_task_id = background_status_task_id(raw_name, &args);
        let expected_step = planner_step.map(|s| s + 1 + idx as u64);
        let call_id = acc.push_antigravity_call(is_run_command, expected_step, status_task_id);
        let (tool_name, input) = shape_tool_call(raw_name, &args);
        acc.add_chars(ContextKey::ToolCalls, length(&tool_name) + length(&input.to_string()));
        acc.tool_call(Some(&call_id), &tool_name, &input, timestamp);
    }
}

fn background_status_task_id(raw_name: &str, args: &Map<String, Value>) -> Option<String> {
    match raw_name {
        "command_status" => {
            first_string(args, &["CommandId", "command_id", "TaskId", "task_id"]).map(str::to_owned)
        }
        "manage_task" => {
            let action = first_string(args, &["Action", "action"]);
            if action.is_none_or(|a| a.eq_ignore_ascii_case("status")) {
                first_string(args, &["TaskId", "task_id", "CommandId", "command_id"])
                    .map(str::to_owned)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn shape_tool_call(raw_name: &str, args: &Map<String, Value>) -> (String, Value) {
    if raw_name == "run_command" {
        let command =
            first_string(args, &["CommandLine", "Command", "command"]).unwrap_or_default();
        return ("Bash".to_owned(), json!({ "command": command }));
    }
    if raw_name == "call_mcp_tool" {
        let tool_name = first_string(args, &["ToolName", "tool_name", "name"])
            .unwrap_or("call_mcp_tool")
            .to_owned();
        let mcp_args = match args.get("Arguments").or_else(|| args.get("arguments")) {
            Some(Value::Object(obj)) => Value::Object(obj.clone()),
            Some(other) => as_object(other).map(Value::Object).unwrap_or_else(|| other.clone()),
            None => Value::Object(Map::new()),
        };
        return (tool_name, mcp_args);
    }
    if raw_name == "search_web" {
        let query = first_string(args, &["query", "Query"]).unwrap_or_default();
        return ("web_search".to_owned(), json!({ "query": query }));
    }
    let norm = crate::antigravity::normalize_tool_name(raw_name);
    let file_path = first_string(args, &PATH_KEYS);
    if norm == "Write"
        && let Some(file_path) = file_path
    {
        let content = first_string(args, &CONTENT_KEYS).unwrap_or_default();
        return ("Write".to_owned(), json!({ "file_path": file_path, "content": content }));
    }
    if norm == "Edit" {
        if raw_name == "apply_patch"
            && let Some(patch) = first_string(args, &["input", "Patch", "patch"])
        {
            return ("apply_patch".to_owned(), json!({ "input": patch }));
        }
        if let Some(file_path) = file_path {
            if let Some(chunks) = args
                .get("ReplacementChunks")
                .or_else(|| args.get("Edits"))
                .and_then(Value::as_array)
            {
                let edits: Vec<Value> = chunks
                    .iter()
                    .filter_map(Value::as_object)
                    .filter_map(|chunk| {
                        let old = first_string(chunk, &OLD_KEYS);
                        let new = first_string(chunk, &NEW_KEYS);
                        (old.is_some() || new.is_some()).then(|| {
                            json!({
                                "old_string": old.unwrap_or_default(),
                                "new_string": new.unwrap_or_default(),
                            })
                        })
                    })
                    .collect();
                if !edits.is_empty() {
                    return (
                        "MultiEdit".to_owned(),
                        json!({ "file_path": file_path, "edits": edits }),
                    );
                }
            }
            let old = first_string(args, &OLD_KEYS);
            let new = first_string(args, &NEW_KEYS);
            if old.is_some() || new.is_some() {
                return (
                    "Edit".to_owned(),
                    json!({
                        "file_path": file_path,
                        "old_string": old.unwrap_or_default(),
                        "new_string": new.unwrap_or_default(),
                    }),
                );
            }
        }
    }
    let mut out = args.clone();
    if let Some(file_path) = file_path
        && !out.contains_key("file_path")
    {
        out.insert("file_path".to_owned(), Value::String(file_path.to_owned()));
    }
    (norm, Value::Object(out))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParsedExitCode {
    None,
    Code(i64),
    Unparseable,
}

impl ParsedExitCode {
    fn is_present(self) -> bool {
        !matches!(self, Self::None)
    }

    fn is_failed(self) -> bool {
        match self {
            Self::None => false,
            Self::Code(code) => code != 0,
            Self::Unparseable => true,
        }
    }
}

/// Remove ANSI escape sequences (CSI, OSC, and 2-byte escapes) so formatted
/// exit-code lines such as `Exit code: \x1b[31m1\x1b[0m` parse cleanly.
fn strip_ansi(text: &str) -> Cow<'_, str> {
    if !text.contains('\x1b') {
        return Cow::Borrowed(text);
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i += 1;
            if i >= bytes.len() {
                break;
            }
            match bytes[i] {
                b'[' => {
                    // CSI sequence: ESC [ ... final byte in 0x40..=0x7e
                    i += 1;
                    while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() {
                        i += 1;
                    }
                }
                b']' => {
                    // OSC sequence: ESC ] ... BEL or ST (ESC \)
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                _ => {
                    // Two-byte escape sequence.
                    i += 1;
                }
            }
        } else {
            let start = i;
            while i < bytes.len() && bytes[i] != 0x1b {
                i += 1;
            }
            out.push_str(&text[start..i]);
        }
    }
    Cow::Owned(out)
}

fn parse_command_exit_code(text: &str) -> ParsedExitCode {
    for line in text.lines() {
        let cleaned = strip_ansi(line);
        let trimmed = cleaned.trim();
        for prefix in [
            "Command exited with code ",
            "command exited with code ",
            "Exit code: ",
            "exit code: ",
            "Exit status: ",
            "exit status: ",
        ] {
            if let Some(rest) = trimmed.strip_prefix(prefix) {
                let token = rest
                    .trim_start()
                    .split(|c: char| !c.is_ascii_digit() && c != '-')
                    .next()
                    .unwrap_or_default();
                return match token.parse::<i64>() {
                    Ok(code) => ParsedExitCode::Code(code),
                    Err(_) => ParsedExitCode::Unparseable,
                };
            }
        }
    }
    ParsedExitCode::None
}

fn next_id_token(after: &str) -> Option<String> {
    let id = after
        .trim_start()
        .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ')'))
        .next()
        .unwrap_or_default();
    (!id.is_empty()).then(|| id.to_owned())
}

fn extract_background_task_id(text: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        for marker in [
            "with task id:",
            "Task id \"",
            "Task ID:",
            "task id:",
            "Command ID:",
            "command id:",
            "command_id:",
        ] {
            if let Some((_, after)) = trimmed.split_once(marker)
                && let Some(id) = next_id_token(after)
            {
                return Some(id);
            }
        }
    }
    None
}

/// Extract the sender/task ID from a `SYSTEM_MESSAGE` envelope.
///
/// When the envelope includes `sender=<id>` before `content=`, that sender is
/// authoritative and we never fall back to a quoted `Task id "..."` inside the
/// message body (which could belong to a different task).
fn extract_system_message_task_id(object: &Map<String, Value>, text: &str) -> Option<String> {
    if let Some(id) = object
        .get("sender")
        .or_else(|| object.get("task_id"))
        .or_else(|| object.get("command_id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    {
        return Some(id.to_owned());
    }
    let first_line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    let header = first_line.split_once("content=").map_or(first_line, |(before, _)| before);
    if let Some((_, after)) = header.split_once("sender=") {
        return next_id_token(after);
    }
    for marker in
        ["Task id \"", "Task ID:", "task id:", "Command ID:", "command id:", "command_id:"]
    {
        if let Some((_, after)) = first_line.split_once(marker)
            && let Some(id) = next_id_token(after)
        {
            return Some(id);
        }
    }
    None
}

fn is_still_running_text(text: &str) -> bool {
    text.contains("running as a background task")
        || text.contains("still running")
        || text.contains("Status: RUNNING")
        || text.contains("Background command started")
}

fn generic_result(acc: &mut Accumulator, object: &Map<String, Value>) {
    let actual_step = object.get("step_index").and_then(Value::as_u64);
    let Some(call) = acc.pop_antigravity_call_for_step(actual_step) else {
        return;
    };
    let text = object.get("content").and_then(Value::as_str).unwrap_or_default();
    acc.add_chars(ContextKey::ToolResults, length(text));

    let status = object.get("status").and_then(Value::as_str);
    let structured_exit = object.get("exit_code").and_then(Value::as_i64);
    let parsed_exit = if call.is_run_command || call.status_task_id.is_some() {
        parse_command_exit_code(text)
    } else {
        ParsedExitCode::None
    };
    let has_explicit_exit = structured_exit.is_some() || parsed_exit.is_present();

    if call.is_run_command {
        let task_id = object
            .get("command_id")
            .or_else(|| object.get("task_id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .or_else(|| extract_background_task_id(text));
        // Only park as a background task when the step status is RUNNING, or
        // when there is no exit code at all, a background task/command ID was
        // issued, and the wrapper reports the command is still running.
        let is_running = status == Some("RUNNING")
            || (!has_explicit_exit && task_id.is_some() && is_still_running_text(text));
        if is_running {
            acc.park_antigravity_bg_call(&call.id, task_id);
            return;
        }
    }

    let status_failed = status.is_some_and(|s| s != "DONE");
    let has_error = object.get("error").and_then(Value::as_str).is_some_and(|err| !err.is_empty())
        || object.get("is_error").and_then(Value::as_bool) == Some(true);
    let exit_failed = match structured_exit {
        Some(code) => code != 0,
        None => parsed_exit.is_failed(),
    };

    if let Some(task_id) = call.status_task_id {
        let still_running =
            status == Some("RUNNING") || (!has_explicit_exit && is_still_running_text(text));
        if !status_failed
            && !has_error
            && !still_running
            && let Some(creates_prs) = acc.antigravity_bg_creates.remove(&task_id)
            && !exit_failed
        {
            acc.credit_opened_prs(text, creates_prs);
        }
        acc.tool_result_with_error(Some(&call.id), text, status_failed || has_error || exit_failed);
        return;
    }

    acc.tool_result_with_error(Some(&call.id), text, status_failed || has_error || exit_failed);
}

fn system_message(acc: &mut Accumulator, object: &Map<String, Value>) {
    let Some(text) = object.get("content").and_then(Value::as_str) else {
        return;
    };
    let Some(task_id) = extract_system_message_task_id(object, text) else {
        return;
    };
    let status = object.get("status").and_then(Value::as_str);
    let status_failed = status.is_some_and(|s| s != "DONE");
    let has_error = object.get("error").and_then(Value::as_str).is_some_and(|err| !err.is_empty())
        || object.get("is_error").and_then(Value::as_bool) == Some(true);
    let structured_exit = object.get("exit_code").and_then(Value::as_i64);
    let parsed_exit = parse_command_exit_code(text);
    let finished_with_error = text.contains("finished with error");
    if !text.contains("finished with result:")
        && !finished_with_error
        && !parsed_exit.is_present()
        && structured_exit.is_none()
        && !status_failed
        && !has_error
    {
        return;
    }
    let Some(creates_prs) = acc.antigravity_bg_creates.remove(&task_id) else {
        return;
    };
    let exit_failed = match structured_exit {
        Some(code) => code != 0,
        None => parsed_exit.is_failed(),
    };
    if !status_failed && !has_error && !finished_with_error && !exit_failed {
        acc.credit_opened_prs(text, creates_prs);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairs_run_command_and_mcp_results_positionally_and_ignores_mentions_and_failures() {
        let mut acc = Accumulator::default();
        for record in [
            json!({"step_index": 0, "type": "USER_INPUT", "content": "<USER_REQUEST>Open a PR</USER_REQUEST>"}),
            // Mention in prose + `gh pr view` + `gh pr create` with exit_code 0
            // + `gh pr create` with no exit_code key ("Command exited with code 0.")
            // + failed `gh pr create` (exit_code 1) + failed `gh pr create` (text exit code 1)
            // + MCP `create_pull_request` + `edit_file`.
            json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "created_at": "2026-12-04T10:00:00Z",
                "content": "Looking at https://github.com/o/r/pull/1 first.",
                "tool_calls": [
                    {"name": "run_command", "args": {"CommandLine": "gh pr view 2", "WaitMsBeforeAsync": 5000}},
                    {"name": "run_command", "args": {"CommandLine": "gh pr create --fill", "WaitMsBeforeAsync": 5000}},
                    {"name": "run_command", "args": {"CommandLine": "gh pr create --fill", "WaitMsBeforeAsync": 5000}},
                    {"name": "run_command", "args": {"CommandLine": "gh pr create --fill", "WaitMsBeforeAsync": 5000}},
                    {"name": "run_command", "args": {"CommandLine": "gh pr create --fill", "WaitMsBeforeAsync": 5000}},
                    {"name": "call_mcp_tool", "args": {"ServerName": "github", "ToolName": "create_pull_request", "Arguments": {"title": "MCP PR"}}},
                    {"name": "edit_file", "args": {"Path": "/ws/a.rs", "Target": "a", "Replacement": "a\nb"}},
                ]
            }),
            json!({"step_index": 2, "type": "GENERIC", "status": "DONE", "exit_code": 0, "content": "https://github.com/o/r/pull/2\n"}),
            json!({"step_index": 3, "type": "GENERIC", "status": "DONE", "exit_code": 0, "content": "Command exited with code 0.\n\nCommand output:\nhttps://github.com/o/r/pull/3\n"}),
            json!({"step_index": 4, "type": "GENERIC", "status": "DONE", "content": "Command exited with code 0.\n\nCommand output:\nhttps://github.com/o/r/pull/6\n"}),
            json!({"step_index": 5, "type": "GENERIC", "status": "DONE", "exit_code": 1, "content": "a pull request already exists:\nhttps://github.com/o/r/pull/4\n"}),
            json!({"step_index": 6, "type": "GENERIC", "status": "DONE", "content": "Command exited with code 1.\n\nCommand output:\nhttps://github.com/o/r/pull/7\n"}),
            json!({"step_index": 7, "type": "GENERIC", "status": "DONE", "content": "{\"url\":\"https://github.com/o/r/pull/5\"}"}),
            json!({"step_index": 8, "type": "GENERIC", "status": "DONE", "content": "Edited /ws/a.rs"}),
        ] {
            ingest(&mut acc, &record);
        }
        let urls: Vec<&str> = acc.pull_requests.keys().map(String::as_str).collect();
        assert_eq!(
            urls,
            [
                "https://github.com/o/r/pull/3",
                "https://github.com/o/r/pull/6",
                "https://github.com/o/r/pull/5",
            ]
        );
        assert_eq!(acc.turns, 1);
        assert_eq!(acc.tool_calls, 7);
        assert_eq!(acc.files["/ws/a.rs"].added, 2);
        assert_eq!(acc.files["/ws/a.rs"].removed, 1);
    }

    #[test]
    fn credits_async_run_command_prs_via_command_status_and_system_message() {
        let mut acc = Accumulator::default();
        for record in [
            json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "run_command", "args": {"CommandLine": "gh pr create --fill"}},
                    {"name": "run_command", "args": {"CommandLine": "gh pr create --fill"}}
                ]
            }),
            json!({
                "step_index": 2,
                "type": "GENERIC",
                "status": "RUNNING",
                "content": "Tool is running as a background task with task id: conv/task-2\n"
            }),
            json!({
                "step_index": 3,
                "type": "GENERIC",
                "status": "RUNNING",
                "content": "Command is still running. Command ID: cmd-3\n"
            }),
            // Background task 2 completes via SYSTEM_MESSAGE.
            json!({
                "step_index": 4,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": "[Message] sender=conv/task-2 content=Task id \"conv/task-2\" finished with result:\nCommand exited with code 0.\n\nCommand output:\nhttps://github.com/o/r/pull/20\n"
            }),
            // Command 3 completes via command_status poll.
            json!({
                "step_index": 5,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "command_status", "args": {"CommandId": "cmd-3"}}
                ]
            }),
            json!({
                "step_index": 6,
                "type": "GENERIC",
                "status": "DONE",
                "content": "Command exited with code 0.\n\nCommand output:\nhttps://github.com/o/r/pull/21\n"
            }),
        ] {
            ingest(&mut acc, &record);
        }
        let urls: Vec<&str> = acc.pull_requests.keys().map(String::as_str).collect();
        assert_eq!(urls, ["https://github.com/o/r/pull/20", "https://github.com/o/r/pull/21"]);
    }

    #[test]
    fn preserves_native_numeric_string_args_and_aligns_across_skipped_steps() {
        let mut acc = Accumulator::default();
        // Full transcript native string args `"123"` / `"42"` must stay strings.
        ingest(
            &mut acc,
            &json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "write_file", "args": {"Path": "123", "Content": "42"}}
                ]
            }),
        );
        assert!(acc.files.contains_key("123"));

        // Truncated transcript (`encoded_args = true`) decodes JSON-encoded values.
        let mut acc_trunc = Accumulator::default();
        ingest_with_encoded_args(
            &mut acc_trunc,
            &json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "run_command", "args": {"CommandLine": "\"gh pr create --fill\"", "WaitMsBeforeAsync": "5000"}}
                ]
            }),
            true,
        );
        ingest_with_encoded_args(
            &mut acc_trunc,
            &json!({"step_index": 2, "type": "GENERIC", "status": "DONE", "exit_code": 0, "content": "https://github.com/o/r/pull/10\n"}),
            true,
        );
        assert_eq!(
            acc_trunc.pull_requests.keys().map(String::as_str).collect::<Vec<_>>(),
            ["https://github.com/o/r/pull/10"]
        );

        // Skipped oversized step_index 11 (`gh pr create`) must NOT shift step_index 12
        // (`gh pr view 8`) onto the create call.
        let mut acc_skip = Accumulator::default();
        ingest(
            &mut acc_skip,
            &json!({
                "step_index": 10,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "run_command", "args": {"CommandLine": "gh pr create --fill"}},
                    {"name": "run_command", "args": {"CommandLine": "gh pr view 8"}}
                ]
            }),
        );
        // step_index 11 was skipped by stream.rs; step_index 12 arrives.
        ingest(
            &mut acc_skip,
            &json!({"step_index": 12, "type": "GENERIC", "status": "DONE", "exit_code": 0, "content": "https://github.com/o/r/pull/8\n"}),
        );
        assert!(acc_skip.pull_requests.is_empty());
    }

    #[test]
    fn hardens_antigravity_exit_codes_sync_output_and_system_message_senders() {
        // 1. Synchronous DONE result with exit_code 0 whose output contains "still running"
        //    must still be credited immediately (not parked as a background task).
        let mut acc_sync = Accumulator::default();
        ingest(
            &mut acc_sync,
            &json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [{"name": "run_command", "args": {"CommandLine": "gh pr create --fill && echo 'CI is still running'"}}]
            }),
        );
        ingest(
            &mut acc_sync,
            &json!({
                "step_index": 2,
                "type": "GENERIC",
                "status": "DONE",
                "exit_code": 0,
                "content": "https://github.com/o/r/pull/19\nCI is still running\n"
            }),
        );
        assert_eq!(
            acc_sync.pull_requests.keys().map(String::as_str).collect::<Vec<_>>(),
            ["https://github.com/o/r/pull/19"]
        );

        // 2. ANSI-colored nonzero exit code in text must be detected as failed.
        let mut acc_ansi = Accumulator::default();
        ingest(
            &mut acc_ansi,
            &json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [{"name": "run_command", "args": {"CommandLine": "gh pr create --fill"}}]
            }),
        );
        ingest(
            &mut acc_ansi,
            &json!({
                "step_index": 2,
                "type": "GENERIC",
                "status": "DONE",
                "content": "Exit code: \x1b[31m1\x1b[0m\nalready exists: https://github.com/o/r/pull/23\n"
            }),
        );
        assert!(acc_ansi.pull_requests.is_empty());

        // 3. SYSTEM_MESSAGE with sender=view-2 quoting `Task id "create-1"` in its content
        //    must NOT hijack create-1's pending PR create; create-1's own completion still works.
        let mut acc_sender = Accumulator::default();
        ingest(
            &mut acc_sender,
            &json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [{"name": "run_command", "args": {"CommandLine": "gh pr create --fill"}}]
            }),
        );
        ingest(
            &mut acc_sender,
            &json!({
                "step_index": 2,
                "type": "GENERIC",
                "status": "RUNNING",
                "content": "Tool is running as a background task with task id: create-1\n"
            }),
        );
        ingest(
            &mut acc_sender,
            &json!({
                "step_index": 3,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": "[Message] sender=view-2 content=Task id \"create-1\" finished with result:\nCommand exited with code 0.\nhttps://github.com/o/r/pull/42\n"
            }),
        );
        assert!(acc_sender.pull_requests.is_empty());
        ingest(
            &mut acc_sender,
            &json!({
                "step_index": 4,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": "[Message] sender=create-1 content=Task id \"create-1\" finished with result:\nCommand exited with code 0.\nhttps://github.com/o/r/pull/99\n"
            }),
        );
        assert_eq!(
            acc_sender.pull_requests.keys().map(String::as_str).collect::<Vec<_>>(),
            ["https://github.com/o/r/pull/99"]
        );

        // 4. Failed SYSTEM_MESSAGE (status: ERROR, exit_code: 1) must NOT credit an existing PR.
        let mut acc_fail = Accumulator::default();
        ingest(
            &mut acc_fail,
            &json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [{"name": "run_command", "args": {"CommandLine": "gh pr create --fill"}}]
            }),
        );
        ingest(
            &mut acc_fail,
            &json!({
                "step_index": 2,
                "type": "GENERIC",
                "status": "RUNNING",
                "content": "Tool is running as a background task with task id: t1\n"
            }),
        );
        ingest(
            &mut acc_fail,
            &json!({
                "step_index": 3,
                "type": "SYSTEM_MESSAGE",
                "status": "ERROR",
                "exit_code": 1,
                "content": "Task id \"t1\" finished with result:\na pull request already exists: https://github.com/o/r/pull/17\n"
            }),
        );
        assert!(acc_fail.pull_requests.is_empty());
    }
}
