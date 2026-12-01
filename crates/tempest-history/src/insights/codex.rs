//! Reading a Codex rollout into an [`Accumulator`].

use serde_json::{Value, json};

use super::{Accumulator, ContextKey, as_object, flatten_text, length};

fn number(value: &Value) -> u64 {
    value.as_f64().filter(|n| n.is_finite() && *n > 0.0).map_or(0, |n| n as u64)
}

/// Take in one record of a rollout.
pub fn ingest(acc: &mut Accumulator, record: &Value) {
    let payload = &record["payload"];
    if !payload.is_object() {
        return;
    }
    let timestamp = record["timestamp"].as_str();
    match record["type"].as_str() {
        Some("session_meta") => {
            if let Some(cwd) = payload["cwd"].as_str() {
                acc.cwd = Some(cwd.to_owned());
            }
            if let Some(branch) =
                payload["git"]["branch"].as_str().filter(|branch| !branch.is_empty())
            {
                acc.git_branch = Some(branch.to_owned());
            }
            for root in payload["runtime_workspace_roots"].as_array().into_iter().flatten() {
                if let Some(root) = root.as_str() {
                    acc.add_directory(root);
                }
            }
            let instructions = payload["base_instructions"]["text"]
                .as_str()
                .or_else(|| payload["instructions"].as_str());
            if let Some(instructions) = instructions {
                acc.add_chars(ContextKey::System, length(instructions));
            }
        }
        Some("turn_context") => {
            if let Some(cwd) = payload["cwd"].as_str() {
                acc.cwd = Some(cwd.to_owned());
            }
            if let Some(model) = payload["model"].as_str().filter(|model| !model.is_empty()) {
                acc.model = Some(model.to_owned());
            }
        }
        Some("compacted") => acc.compacted(),
        Some("event_msg") => match payload["type"].as_str() {
            Some("token_count") if !payload["info"].is_null() => {
                let info = &payload["info"];
                let last = &info["last_token_usage"];
                let used =
                    number(&last["input_tokens"]).saturating_add(number(&last["output_tokens"]));
                if used > 0 {
                    acc.used_tokens = Some(used);
                }
                let window = number(&info["model_context_window"]);
                if window > 0 {
                    acc.window_tokens = Some(window);
                }
            }
            Some("user_message") => acc.turns += 1,
            Some("context_compacted") => acc.compacted(),
            _ => {}
        },
        Some("response_item") => response_item(acc, payload, timestamp),
        _ => {}
    }
}

fn response_item(acc: &mut Accumulator, item: &Value, timestamp: Option<&str>) {
    let name = item["name"].as_str().unwrap_or_default();
    let call_id = item["call_id"].as_str();
    match item["type"].as_str() {
        Some("message") => {
            let text = flatten_text(&item["content"]);
            let key = match item["role"].as_str() {
                Some("developer" | "system") => ContextKey::System,
                Some("assistant") => ContextKey::Assistant,
                // What the harness adds in the user's name.
                _ if text.trim_start().starts_with('<') || text.starts_with("# AGENTS.md") => {
                    ContextKey::Attachments
                }
                _ => ContextKey::User,
            };
            acc.add_chars(key, length(&text));
        }
        Some("reasoning") => {
            acc.add_chars(ContextKey::Assistant, length(&flatten_text(&item["summary"])))
        }
        Some("function_call") => {
            let arguments = match &item["arguments"] {
                Value::String(text) => text.clone(),
                Value::Null => "{}".to_owned(),
                other => other.to_string(),
            };
            acc.add_chars(ContextKey::ToolCalls, length(name) + length(&arguments));
            let input = Value::String(arguments);
            let input = as_object(&input).map(Value::Object).unwrap_or(input);
            acc.tool_call(call_id, name, &input, timestamp);
        }
        Some("custom_tool_call") => {
            let input = match &item["input"] {
                Value::String(text) => text.clone(),
                Value::Null => "\"\"".to_owned(),
                other => other.to_string(),
            };
            acc.add_chars(ContextKey::ToolCalls, length(name) + length(&input));
            acc.tool_call(call_id, name, &Value::String(input), timestamp);
        }
        Some("local_shell_call") => {
            acc.tool_call(
                call_id,
                "shell",
                &json!({"command": item["action"]["command"]}),
                timestamp,
            );
        }
        Some("function_call_output" | "custom_tool_call_output" | "local_shell_call_output") => {
            let text = flatten_text(&item["output"]);
            acc.add_chars(ContextKey::ToolResults, length(&text));
            acc.tool_result(call_id, &text);
        }
        Some("web_search_call") => {
            let action = &item["action"];
            let one = [action["query"].clone()];
            let queries = action["queries"].as_array().map_or(&one[..], Vec::as_slice);
            for query in queries.iter().filter_map(Value::as_str).filter(|query| !query.is_empty())
            {
                acc.tool_call(None, "web_search", &json!({"query": query}), timestamp);
            }
            if let Some(url) = action["url"].as_str() {
                acc.tool_call(None, "web_fetch", &json!({"url": url}), timestamp);
            }
        }
        _ => {}
    }
}
