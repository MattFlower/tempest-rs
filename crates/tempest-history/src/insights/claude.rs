//! Reading a Claude Code transcript into an [`Accumulator`].

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use super::{Accumulator, ContextKey, flatten_text, length};

/// What an image is counted as, in characters.
const IMAGE_CHARS: usize = 6000;

static ADD_DIR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)<command-name>/add-dir</command-name>.*?<command-args>(.*?)</command-args>")
        .unwrap()
});

fn number(value: Option<&Value>) -> u64 {
    value.and_then(Value::as_f64).filter(|n| n.is_finite() && *n > 0.0).map_or(0, |n| n as u64)
}

/// Take in one record of a transcript.
pub fn ingest(acc: &mut Accumulator, record: &Value) {
    let Some(object) = record.as_object() else {
        return;
    };
    // What a subagent did is not this session's.
    if object
        .get("isSidechain")
        .is_some_and(|flag| flag.as_bool() != Some(false) && !flag.is_null())
    {
        return;
    }
    let text = |key: &str| object.get(key).and_then(Value::as_str).filter(|text| !text.is_empty());
    if let Some(cwd) = text("cwd") {
        acc.cwd = Some(cwd.to_owned());
    }
    if let Some(branch) = text("gitBranch").filter(|branch| *branch != "HEAD") {
        acc.git_branch = Some(branch.to_owned());
    }
    if let Some(slug) = text("slug") {
        acc.add_slug(slug);
    }
    let timestamp = text("timestamp");
    match text("type") {
        Some("custom-title") => {
            if let Some(title) = object.get("customTitle").and_then(Value::as_str) {
                acc.title = Some(title.to_owned());
            }
        }
        Some("summary") => {
            if acc.title.as_deref().is_none_or(str::is_empty)
                && let Some(summary) = object.get("summary").and_then(Value::as_str)
            {
                acc.title = Some(summary.to_owned());
            }
        }
        Some("attachment") => attachment(acc, record),
        Some("file-history-snapshot") => file_history(acc, record),
        Some("system") => {
            if text("subtype") == Some("compact_boundary") {
                acc.compacted();
            }
        }
        Some("user") => user(acc, record),
        Some("assistant") => assistant(acc, record, timestamp),
        _ => {}
    }
}

fn attachment(acc: &mut Accumulator, record: &Value) {
    let attachment = &record["attachment"];
    let kind = attachment["type"].as_str();
    if kind == Some("environment") && attachment["snapshot"].is_object() {
        let snapshot = &attachment["snapshot"];
        if let Some(dir) = snapshot["workingDirectory"].as_str() {
            acc.cwd = Some(dir.to_owned());
        }
        if let Some(is_worktree) = snapshot["isWorktree"].as_bool() {
            acc.is_worktree = Some(is_worktree);
        }
        for dir in snapshot["additionalWorkingDirectories"].as_array().into_iter().flatten() {
            if let Some(dir) = dir.as_str().or_else(|| dir["path"].as_str()) {
                acc.add_directory(dir);
            }
        }
    }
    if kind == Some("model")
        && let Some(model) = attachment["identity"]["modelId"].as_str()
    {
        acc.model = Some(model.to_owned());
    }
    acc.add_chars(ContextKey::Attachments, length(&flatten_text(&record["rendered"])));
}

fn file_history(acc: &mut Accumulator, record: &Value) {
    let Some(backups) = record["snapshot"]["trackedFileBackups"].as_object() else {
        return;
    };
    for (key, backup) in backups {
        let Some(version) = backup["version"].as_u64() else {
            continue;
        };
        // The key may be relative; the directory it was really in is given.
        let path = match backup["realParentDir"].as_str() {
            Some(dir) => {
                let name = key.rsplit('/').next().unwrap_or(key);
                Path::new(dir).join(name).to_string_lossy().into_owned()
            }
            None => key.clone(),
        };
        acc.record_file_backup(
            &path,
            version,
            backup["backupFileName"].as_str().map(str::to_owned),
        );
    }
}

fn user(acc: &mut Accumulator, record: &Value) {
    let is_meta = record["isMeta"].as_bool() == Some(true);
    let content = &record["message"]["content"];
    if let Some(text) = content.as_str() {
        if let Some(found) = ADD_DIR.captures(text) {
            acc.add_directory(&found[1]);
        }
        acc.add_chars(ContextKey::User, length(text));
        // What the harness sends in the user's name is not a turn.
        if !is_meta && record["isCompactSummary"].as_bool() != Some(true) && !text.starts_with('<')
        {
            acc.turns += 1;
        }
        return;
    }
    let mut counted_turn = false;
    for block in content.as_array().into_iter().flatten() {
        match block["type"].as_str() {
            Some("tool_result") => {
                let text = flatten_text(&block["content"]);
                acc.add_chars(ContextKey::ToolResults, length(&text));
                let images = block["content"].as_array().into_iter().flatten();
                for _ in images.filter(|inner| inner["type"].as_str() == Some("image")) {
                    acc.add_chars(ContextKey::ToolResults, IMAGE_CHARS);
                }
                let is_error = block["is_error"].as_bool() == Some(true);
                acc.tool_result_with_error(block["tool_use_id"].as_str(), &text, is_error);
            }
            Some("text") => {
                let Some(text) = block["text"].as_str() else {
                    continue;
                };
                acc.add_chars(ContextKey::User, length(text));
                if !counted_turn && !is_meta && !text.starts_with('<') {
                    acc.turns += 1;
                    counted_turn = true;
                }
            }
            Some("image") => acc.add_chars(ContextKey::User, IMAGE_CHARS),
            _ => {}
        }
    }
}

fn assistant(acc: &mut Accumulator, record: &Value, timestamp: Option<&str>) {
    let message = &record["message"];
    if !message.is_object() {
        return;
    }
    if let Some(model) =
        message["model"].as_str().filter(|model| !model.is_empty() && *model != "<synthetic>")
    {
        acc.model = Some(model.to_owned());
    }
    if let Some(usage) = message["usage"].as_object() {
        let used: u64 = [
            "input_tokens",
            "cache_creation_input_tokens",
            "cache_read_input_tokens",
            "output_tokens",
        ]
        .iter()
        .map(|key| number(usage.get(*key)))
        .fold(0, u64::saturating_add);
        if used > 0 {
            acc.used_tokens = Some(used);
        }
    }
    for block in message["content"].as_array().into_iter().flatten() {
        match block["type"].as_str() {
            Some("text") => {
                if let Some(text) = block["text"].as_str() {
                    acc.add_chars(ContextKey::Assistant, length(text));
                }
            }
            Some("thinking") => {
                if let Some(thinking) = block["thinking"].as_str() {
                    acc.add_chars(ContextKey::Assistant, length(thinking));
                }
            }
            Some("tool_use") => {
                let Some(name) = block["name"].as_str() else {
                    continue;
                };
                let input = match &block["input"] {
                    Value::Null => Value::Object(Default::default()),
                    input => input.clone(),
                };
                acc.add_chars(ContextKey::ToolCalls, length(name) + length(&input.to_string()));
                acc.tool_call(block["id"].as_str(), name, &input, timestamp);
            }
            _ => {}
        }
    }
}

/// How large Claude's context window is: a million tokens for the
/// models that say so, or once more than the usual has been used.
pub fn context_window(model: Option<&str>, used_tokens: Option<u64>) -> u64 {
    let long = model.is_some_and(|model| model.to_lowercase().contains("[1m]"));
    if long || used_tokens.unwrap_or(0) > 200_000 { 1_000_000 } else { 200_000 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn failed_claude_tool_result_does_not_credit_existing_pr() {
        let mut acc = Accumulator::default();
        ingest(
            &mut acc,
            &json!({
                "type": "assistant",
                "message": {
                    "content": [
                        {"type": "tool_use", "id": "c1", "name": "Bash", "input": {"command": "gh pr create --fill"}},
                        {"type": "tool_use", "id": "c2", "name": "Bash", "input": {"command": "gh pr create --fill"}}
                    ]
                }
            }),
        );
        ingest(
            &mut acc,
            &json!({
                "type": "user",
                "message": {
                    "content": [
                        {
                            "type": "tool_result",
                            "tool_use_id": "c1",
                            "is_error": true,
                            "content": "a pull request already exists:\nhttps://github.com/o/r/pull/8\n"
                        },
                        {
                            "type": "tool_result",
                            "tool_use_id": "c2",
                            "is_error": false,
                            "content": "https://github.com/o/r/pull/9\n"
                        }
                    ]
                }
            }),
        );
        let urls: Vec<&str> = acc.pull_requests.keys().map(String::as_str).collect();
        assert_eq!(urls, ["https://github.com/o/r/pull/9"]);
    }
}
