//! Reading a Mistral Vibe session (legacy 2.x `messages.jsonl` or unified 3.x
//! `generations/*/checkpoint.json` + `journal/*.jsonl`) into an [`Accumulator`].

use std::path::Path;

use serde_json::{Map, Value};

use super::accumulator::{Accumulator, ContextKey, as_object, flatten_text, length};

/// Ingest a Mistral Vibe session directory or `messages.jsonl` file into `acc`.
/// When `all` is `false` (remote incremental checkpoint fetching), returns
/// `None` if no checkpoint in `path` held messages yet so the caller can fetch
/// older checkpoints.
pub fn ingest_session_files(acc: &mut Accumulator, path: &Path, all: bool) -> Option<()> {
    if path.is_dir() {
        let meta = crate::vibe::read_session_meta(path);
        if acc.cwd.is_none()
            && let Some(cwd) = meta.cwd.filter(|cwd| !cwd.is_empty())
        {
            acc.cwd = Some(cwd);
        }
        if acc.git_branch.is_none()
            && let Some(branch) = meta.git_branch.filter(|branch| !branch.is_empty())
        {
            acc.git_branch = Some(branch);
        }
        if acc.title.is_none()
            && let Some(title) = meta.title.filter(|title| !title.is_empty())
        {
            acc.title = Some(title);
        }
    }
    let crate::vibe::SessionRecords { older_checkpoints, records, journal_extras } =
        crate::vibe::read_session_records(path, all)?;
    // Scan older checkpoint generations for opened PRs without double-counting
    // turns, tool calls, or file edits (in case context shortening dropped the
    // PR creation turn from the newest checkpoint).
    for older in &older_checkpoints {
        let mut scan = Accumulator::default();
        for record in older {
            ingest_record(&mut scan, record);
        }
        for (url, pr) in scan.pull_requests {
            acc.pull_requests.entry(url).or_insert(pr);
        }
    }
    for record in &records {
        ingest_record(acc, record);
    }
    for extra in journal_extras {
        if let Some(text) = extra.text_content {
            acc.add_chars(ContextKey::User, length(&text));
            acc.turns += 1;
        }
    }
    Some(())
}

/// Take in one raw chat message object from a Vibe transcript.
pub fn ingest_record(acc: &mut Accumulator, obj: &Map<String, Value>) {
    let timestamp = obj
        .get("timestamp")
        .or_else(|| obj.get("created_at"))
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty());
    match obj.get("role").and_then(Value::as_str) {
        Some("user") => user(acc, obj),
        Some("assistant") => assistant(acc, obj, timestamp),
        Some("tool") => tool_result(acc, obj),
        _ => {}
    }
}

fn user(acc: &mut Accumulator, obj: &Map<String, Value>) {
    let Some(content) = obj.get("content") else {
        return;
    };
    if let Some(text) = content.as_str() {
        if !text.trim().is_empty() {
            acc.add_chars(ContextKey::User, length(text));
            acc.turns += 1;
        }
        return;
    }
    let mut counted_turn = false;
    for block in content.as_array().into_iter().flatten() {
        match block["type"].as_str() {
            Some("tool_result") => {
                let raw_text = flatten_text(&block["content"]);
                let id = block["tool_use_id"]
                    .as_str()
                    .or_else(|| block["tool_call_id"].as_str())
                    .filter(|id| !id.is_empty());
                let explicit_error = block["is_error"].as_bool() == Some(true)
                    || block["isError"].as_bool() == Some(true);
                finish_tool_result(acc, id, &raw_text, explicit_error);
            }
            Some("text") | Some("input_text") => {
                if let Some(text) = block["text"].as_str()
                    && !text.trim().is_empty()
                {
                    acc.add_chars(ContextKey::User, length(text));
                    if !counted_turn {
                        acc.turns += 1;
                        counted_turn = true;
                    }
                }
            }
            _ => {}
        }
    }
}

fn assistant(acc: &mut Accumulator, obj: &Map<String, Value>, timestamp: Option<&str>) {
    match obj.get("content") {
        Some(Value::String(text)) if !text.is_empty() => {
            acc.add_chars(ContextKey::Assistant, length(text));
        }
        Some(Value::Array(items)) => {
            for item in items {
                let Some(block) = item.as_object() else {
                    continue;
                };
                match block.get("type").and_then(Value::as_str) {
                    Some("text") | Some("input_text") | Some("output_text") => {
                        if let Some(text) = block.get("text").and_then(Value::as_str) {
                            acc.add_chars(ContextKey::Assistant, length(text));
                        }
                    }
                    Some("tool_use") | Some("tool_call") => {
                        ingest_tool_call_block(acc, block, timestamp);
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }

    if let Some(calls) = obj.get("tool_calls").and_then(Value::as_array) {
        for call in calls {
            if let Some(block) = call.as_object() {
                ingest_tool_call_block(acc, block, timestamp);
            }
        }
    }
}

fn ingest_tool_call_block(
    acc: &mut Accumulator,
    block: &Map<String, Value>,
    timestamp: Option<&str>,
) {
    let (raw_name, raw_args) = if let Some(func) = block.get("function").and_then(Value::as_object)
    {
        (func.get("name").and_then(Value::as_str), func.get("arguments"))
    } else {
        (
            block.get("name").and_then(Value::as_str),
            block.get("input").or_else(|| block.get("arguments")),
        )
    };
    let Some(raw_name) = raw_name.filter(|name| !name.is_empty()) else {
        return;
    };
    let id = block
        .get("id")
        .or_else(|| block.get("tool_call_id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    let input = match raw_args {
        Some(Value::Object(map)) => Value::Object(map.clone()),
        Some(other) => as_object(other).map(Value::Object).unwrap_or_else(|| other.clone()),
        None => Value::Object(Map::new()),
    };
    let name = crate::vibe::normalize_tool_name(raw_name);
    acc.add_chars(ContextKey::ToolCalls, length(&name) + length(&input.to_string()));
    acc.tool_call(id, &name, &input, timestamp);
}

fn tool_result(acc: &mut Accumulator, obj: &Map<String, Value>) {
    let raw_text = obj.get("content").map(flatten_text).unwrap_or_default();
    let id = obj
        .get("tool_call_id")
        .or_else(|| obj.get("toolCallId"))
        .or_else(|| obj.get("id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    let explicit_error =
        obj.get("is_error").or_else(|| obj.get("isError")).and_then(Value::as_bool) == Some(true)
            || obj
                .get("error")
                .is_some_and(|v| !v.is_null() && v.as_str().is_none_or(|s| !s.is_empty()));
    finish_tool_result(acc, id, &raw_text, explicit_error);
}

fn finish_tool_result(
    acc: &mut Accumulator,
    id: Option<&str>,
    raw_text: &str,
    explicit_error: bool,
) {
    acc.add_chars(ContextKey::ToolResults, length(raw_text));
    let (scan_text, payload_error) = unwrap_vibe_tool_payload(raw_text);
    acc.tool_result_with_error(
        id,
        scan_text.as_deref().unwrap_or(raw_text),
        explicit_error || payload_error,
    );
}

/// If a Vibe bash tool result is serialized as JSON (`{"stdout": ..., "returncode": 0}`),
/// inspect its return code and prefer `stdout` when scanning for created PRs.
fn unwrap_vibe_tool_payload(text: &str) -> (Option<String>, bool) {
    let trimmed = text.trim();
    if !trimmed.starts_with('{') {
        return (None, false);
    }
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) else {
        return (None, false);
    };
    let code = ["returncode", "exit_code", "return_code"]
        .into_iter()
        .find_map(|key| map.get(key).and_then(Value::as_i64));
    let failed = code.is_some_and(|c| c != 0);
    let stdout = map.get("stdout").and_then(Value::as_str).map(str::to_owned);
    (stdout, failed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extracts_opened_prs_from_legacy_and_unified_vibe_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("legacy");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(
            legacy.join("meta.json"),
            json!({"environment": {"working_directory": "/ws/app"}}).to_string(),
        )
        .unwrap();
        let messages = [
            json!({"role": "user", "content": "Open a PR"}).to_string(),
            json!({
                "role": "assistant",
                "content": "Mentioning https://github.com/o/r/pull/1",
                "tool_calls": [
                    {
                        "id": "call_1",
                        "function": {"name": "bash", "arguments": "{\"command\":\"gh pr view 2\"}"}
                    },
                    {
                        "id": "call_2",
                        "function": {"name": "bash", "arguments": "{\"command\":\"gh pr create --fill\"}"}
                    },
                    {
                        "id": "call_3",
                        "function": {"name": "bash", "arguments": "{\"command\":\"gh pr create --fill\"}"}
                    },
                    {
                        "id": "call_4",
                        "function": {"name": "edit", "arguments": "{\"path\":\"src/lib.rs\",\"old_string\":\"a\",\"new_string\":\"a\\nb\"}"}
                    },
                    {
                        "id": "call_5",
                        "function": {"name": "bash", "arguments": "{\"command\":\"gh pr create --fill\"}"}
                    }
                ]
            })
            .to_string(),
            json!({"role": "tool", "tool_call_id": "call_1", "content": "https://github.com/o/r/pull/2\n"}).to_string(),
            json!({"role": "tool", "tool_call_id": "call_2", "content": "{\"stdout\":\"https://github.com/o/r/pull/3\\n\",\"stderr\":\"\",\"returncode\":0}"}).to_string(),
            json!({"role": "tool", "tool_call_id": "call_3", "content": "{\"stdout\":\"\",\"stderr\":\"already exists: https://github.com/o/r/pull/4\",\"returncode\":1}"}).to_string(),
            json!({"role": "tool", "tool_call_id": "call_4", "content": "ok"}).to_string(),
            // User-role `tool_result` block with failed returncode must also be filtered.
            json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "call_5",
                    "content": "{\"returncode\":1,\"stdout\":\"\",\"stderr\":\"already exists: https://github.com/o/r/pull/8\"}"
                }]
            })
            .to_string(),
        ]
        .join("\n");
        std::fs::write(legacy.join("messages.jsonl"), messages).unwrap();

        let mut acc = Accumulator::default();
        assert!(ingest_session_files(&mut acc, &legacy, true).is_some());
        let urls: Vec<&str> = acc.pull_requests.keys().map(String::as_str).collect();
        assert_eq!(urls, ["https://github.com/o/r/pull/3"]);
        assert_eq!(acc.cwd.as_deref(), Some("/ws/app"));
        assert_eq!(acc.turns, 1);
        assert_eq!(acc.tool_calls, 5);
        assert_eq!(acc.files["/ws/app/src/lib.rs"].added, 2);

        // Unified 3.x: PR opened in an older generation survives context shortening
        // in a newer generation, and a system-only newest generation falls back to
        // the older readable generation.
        let unified = dir.path().join("unified");
        let gen1 = unified.join("generations/0000000000000001");
        let gen2 = unified.join("generations/0000000000000002");
        let gen3 = unified.join("generations/0000000000000003");
        std::fs::create_dir_all(&gen1).unwrap();
        std::fs::create_dir_all(&gen2).unwrap();
        std::fs::create_dir_all(&gen3).unwrap();
        std::fs::write(
            gen1.join("checkpoint.json"),
            json!({
                "context": {
                    "messages": [
                        {"role": "user", "content": "Ship it"},
                        {
                            "role": "assistant",
                            "content": "See https://github.com/o/r/pull/9",
                            "tool_calls": [{
                                "id": "u1",
                                "function": {"name": "bash", "arguments": "{\"command\":\"gh pr create --fill\"}"}
                            }]
                        },
                        {"role": "tool", "tool_call_id": "u1", "content": "https://github.com/o/r/pull/10\n"}
                    ]
                }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            gen2.join("checkpoint.json"),
            json!({
                "context": {
                    "messages": [
                        {"role": "user", "content": "Follow up after compaction"},
                        {"role": "assistant", "content": "All set."}
                    ]
                }
            })
            .to_string(),
        )
        .unwrap();
        // System-only newest generation must not hide gen2/gen1.
        std::fs::write(
            gen3.join("checkpoint.json"),
            json!({
                "context": {
                    "messages": [
                        {"role": "system", "content": "summary only"}
                    ]
                }
            })
            .to_string(),
        )
        .unwrap();
        let mut acc2 = Accumulator::default();
        assert!(ingest_session_files(&mut acc2, &unified, true).is_some());
        let urls2: Vec<&str> = acc2.pull_requests.keys().map(String::as_str).collect();
        assert_eq!(urls2, ["https://github.com/o/r/pull/10"]);
        assert_eq!(acc2.turns, 1, "turns come from the latest readable checkpoint only");
    }
}
