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

/// Format a UNIX epoch timestamp in milliseconds as an ISO-8601 UTC string
/// (`YYYY-MM-DDTHH:MM:SS.mmmZ`). Self-contained so `tempest-history` stays
/// independent of `tempest_core::time`.
pub fn iso8601_utc(ms: u64) -> String {
    let secs = ms / 1000;
    let millis = ms % 1000;
    let days = (secs / 86_400) as i64;
    let sod = secs % 86_400;
    let hour = sod / 3600;
    let minute = (sod % 3600) / 60;
    let second = sod % 60;
    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Where Mistral Vibe keeps its home directory (`$VIBE_HOME` or `$HOME/.vibe`).
pub fn default_vibe_home() -> PathBuf {
    std::env::var_os("VIBE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default().join(".vibe")
        })
}

/// Default Mistral Vibe session log directory (`$VIBE_HOME/logs/session`).
pub fn default_sessions_dir() -> PathBuf {
    default_vibe_home().join("logs").join("session")
}

/// Session metadata extracted from `meta.json` (and `listing-summary.json` when present).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VibeSessionMeta {
    pub session_id: Option<String>,
    pub parent_session_id: Option<String>,
    /// True only when metadata marks this session as a spawned child subagent
    /// (never set merely because `parent_session_id` is present, since user
    /// forks also carry `parent_session_id`).
    pub is_subagent: bool,
    pub cwd: Option<String>,
    pub git_branch: Option<String>,
    pub title: Option<String>,
    pub first_prompt: Option<String>,
    pub created_at: Option<String>,
    pub modified_at: Option<String>,
}

fn timestamp_field(obj: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    for key in keys {
        match obj.get(*key) {
            Some(Value::String(s)) if !s.trim().is_empty() => return Some(s.trim().to_owned()),
            Some(Value::Number(n)) => {
                if let Some(ms) = n.as_u64() {
                    return Some(iso8601_utc(ms));
                }
            }
            _ => {}
        }
    }
    None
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
        if string_field(&obj, "spawned_by_session_id").is_some() {
            meta.is_subagent = true;
        }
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
        if entry
            .get("identity")
            .and_then(Value::as_object)
            .and_then(|id| id.get("kind"))
            .and_then(Value::as_str)
            == Some("subagent")
        {
            meta.is_subagent = true;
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
            if meta.created_at.is_none() {
                meta.created_at = timestamp_field(session, &["createdAt", "created_at"]);
            }
            if meta.modified_at.is_none() {
                meta.modified_at = timestamp_field(session, &["updatedAt", "updated_at"]);
            }
        }
        if let Some(md) = entry.get("metadata").and_then(Value::as_object) {
            if string_field(md, "subagent_spawn_key").is_some() {
                meta.is_subagent = true;
            }
            if meta.cwd.is_none() {
                meta.cwd = string_field(md, "cwd").or_else(|| string_field(md, "origin_cwd"));
            }
        }
    }

    meta
}

/// Safely resolve a Vibe session directory (unified or legacy) under
/// `vibe_home/logs/session`, rejecting path separators, `..`, and contradictory
/// full session IDs in `meta.json`.
pub fn resolve_session_dir(vibe_home: &Path, session_id: &str) -> Option<PathBuf> {
    if session_id.is_empty()
        || session_id.len() > 128
        || session_id.starts_with(['.', '-'])
        || session_id.contains(['/', '\\', '\0'])
        || session_id.contains("..")
    {
        return None;
    }
    let sessions = vibe_home.join("logs").join("session");
    let unified = sessions.join("unified").join(session_id);
    if unified.is_dir() {
        return Some(unified);
    }
    let short = session_id.get(..8).unwrap_or(session_id);
    std::fs::read_dir(&sessions).ok()?.flatten().map(|entry| entry.path()).find(|path| {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        if !name.starts_with("session_") || !path.is_dir() {
            return false;
        }
        let recorded = read_session_meta(path).session_id;
        match recorded {
            Some(found) => found == session_id,
            None => {
                name.ends_with(&format!("_{session_id}")) || name.ends_with(&format!("_{short}"))
            }
        }
    })
}

/// Safely resolve a Vibe session by ID under `vibe_home` and parse its messages.
pub fn parse_session_by_id(vibe_home: &Path, session_id: &str) -> Vec<ParsedMessage> {
    resolve_session_dir(vibe_home, session_id)
        .map(|dir| parse_session_path(&dir))
        .unwrap_or_default()
}

/// Composite `(max_mtime_ms, fingerprint)` across a Vibe session's transcript
/// files so cache checks detect appends and in-place rewrites of
/// `messages.jsonl`, `generations/*/checkpoint.json`, and `journal/*.jsonl`.
pub fn transcript_stamp(path: &Path) -> Option<(u64, u64)> {
    use std::time::UNIX_EPOCH;
    if path.is_file() {
        return crate::claude_cache::file_stamp(path);
    }
    if !path.is_dir() {
        return None;
    }
    let mut files: Vec<PathBuf> = [
        path.join("meta.json"),
        path.join("listing-summary.json"),
        path.join("CURRENT"),
        path.join("messages.jsonl"),
    ]
    .into_iter()
    .filter(|p| p.is_file())
    .collect();

    if let Ok(entries) = std::fs::read_dir(path.join("generations")) {
        for entry in entries.flatten() {
            let ckpt = entry.path().join("checkpoint.json");
            if ckpt.is_file() {
                files.push(ckpt);
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(path.join("journal")) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().is_some_and(|ext| ext == "jsonl") && p.is_file() {
                files.push(p);
            }
        }
    }
    files.sort();

    let mut max_mtime_ms: u64 = 0;
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |h: &mut u64, bytes: &[u8]| {
        for &b in bytes {
            *h ^= u64::from(b);
            *h = h.wrapping_mul(0x0100_0000_01b3);
        }
    };
    for file in files {
        let Ok(meta) = std::fs::metadata(&file) else {
            continue;
        };
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0u128, |d| d.as_nanos());
        max_mtime_ms = max_mtime_ms.max((mtime_ns / 1_000_000) as u64);
        mix(&mut hash, file.to_string_lossy().as_bytes());
        mix(&mut hash, &mtime_ns.to_le_bytes());
        mix(&mut hash, &meta.len().to_le_bytes());
    }
    Some((max_mtime_ms, hash))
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
/// recorded before or after the latest checkpoint, returning `(seq, message)`.
fn parse_journal_line(line: &str) -> Option<(Option<u64>, ParsedMessage)> {
    let Value::Object(obj) = serde_json::from_str::<Value>(line.trim()).ok()? else {
        return None;
    };
    let seq = obj.get("seq").and_then(Value::as_u64);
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
            Some((
                seq,
                ParsedMessage {
                    kind: MessageKind::User,
                    uuid: string_field(params, "clientUserMessageId"),
                    timestamp: None,
                    session_id: string_field(params, "sessionId"),
                    git_branch: None,
                    cwd: None,
                    text_content: Some(text),
                    tool_calls: Vec::new(),
                    searchable_text,
                },
            ))
        }
        _ => None,
    }
}

/// Parse messages from either a session directory (unified or legacy) or a
/// direct `messages.jsonl` file path.
pub fn parse_session_path(path: &Path) -> Vec<ParsedMessage> {
    parse_session_files(path, true).unwrap_or_default()
}

/// [`parse_session_path`]. If the checkpoints here are not `all` there are,
/// none when one was needed and these have no messages.
pub(crate) fn parse_session_files(path: &Path, all: bool) -> Option<Vec<ParsedMessage>> {
    let legacy = |file: &Path| {
        Some(stream::collect_file(file, Budget::WHOLE, parse_legacy_line).unwrap_or_default())
    };
    if path.is_file() {
        return legacy(path);
    }
    if !path.is_dir() {
        return Some(Vec::new());
    }

    // Legacy layout: `<dir>/messages.jsonl`.
    let file = path.join("messages.jsonl");
    if file.is_file() {
        return legacy(&file);
    }

    // Unified layout: read the newest generation's `checkpoint.json`, then
    // append any newer journal user prompts not yet captured in the checkpoint.
    let (mut messages, checkpoint_seq) = read_latest_checkpoint_messages(path);
    if messages.is_empty() && !all {
        return None;
    }
    let journal = read_journal_messages(path);
    if messages.is_empty() {
        return Some(journal.into_iter().map(|(_, msg)| msg).collect());
    }
    append_uncheckpointed_journal_prompts(&mut messages, checkpoint_seq, journal);
    Some(messages)
}

fn append_uncheckpointed_journal_prompts(
    messages: &mut Vec<ParsedMessage>,
    checkpoint_seq: Option<u64>,
    journal: Vec<(Option<u64>, ParsedMessage)>,
) {
    if journal.is_empty() {
        return;
    }
    let checkpoint_users: Vec<(Option<&str>, Option<&str>)> = messages
        .iter()
        .filter(|m| m.kind == MessageKind::User)
        .map(|m| (m.uuid.as_deref(), m.text_content.as_deref().map(str::trim)))
        .collect();
    let mut cursor = 0usize;
    let mut extras = Vec::new();
    for (seq, msg) in journal {
        if let (Some(watermark), Some(entry_seq)) = (checkpoint_seq, seq)
            && entry_seq <= watermark
        {
            continue;
        }
        if let Some(id) = msg.uuid.as_deref()
            && checkpoint_users.iter().any(|(u, _)| *u == Some(id))
        {
            continue;
        }
        let text = msg.text_content.as_deref().map(str::trim);
        if let Some(offset) = checkpoint_users[cursor..].iter().position(|(u, t)| {
            (msg.uuid.is_some() && *u == msg.uuid.as_deref()) || (text.is_some() && *t == text)
        }) {
            cursor += offset + 1;
            continue;
        }
        extras.push(msg);
    }
    messages.extend(extras);
}

fn checkpoint_seq_watermark(value: &Value) -> Option<u64> {
    let pick = |obj: &Map<String, Value>| {
        ["seq", "journal_seq", "last_seq", "applied_seq", "checkpoint_seq"]
            .into_iter()
            .find_map(|k| obj.get(k).and_then(Value::as_u64))
    };
    value
        .as_object()
        .and_then(pick)
        .or_else(|| value.get("metadata").and_then(Value::as_object).and_then(pick))
}

pub(crate) struct SessionRecords {
    /// Earlier checkpoint generations (oldest first) before the newest readable
    /// checkpoint, used to recover PR creations dropped by context shortening.
    pub older_checkpoints: Vec<Vec<Map<String, Value>>>,
    pub records: Vec<Map<String, Value>>,
    pub journal_extras: Vec<ParsedMessage>,
}

/// Read raw chat message objects from a Vibe session (including `role: "tool"`
/// results and `tool_calls` IDs) together with any uncheckpointed journal user
/// prompts and earlier generations' checkpoints. Returns `None` when `all` is
/// `false` and no checkpoint in `path` held a readable conversation yet.
pub(crate) fn read_session_records(path: &Path, all: bool) -> Option<SessionRecords> {
    let legacy = |file: &Path| {
        let records = stream::collect_file(
            file,
            Budget::WHOLE,
            |line| match serde_json::from_str::<Value>(line.trim()).ok()? {
                Value::Object(obj) => Some(obj),
                _ => None,
            },
        )
        .unwrap_or_default();
        Some(SessionRecords { older_checkpoints: Vec::new(), records, journal_extras: Vec::new() })
    };
    if path.is_file() {
        return legacy(path);
    }
    if !path.is_dir() {
        return Some(SessionRecords {
            older_checkpoints: Vec::new(),
            records: Vec::new(),
            journal_extras: Vec::new(),
        });
    }
    let file = path.join("messages.jsonl");
    if file.is_file() {
        return legacy(&file);
    }
    let (older_checkpoints, raw_messages, checkpoint_seq) = read_checkpoint_generations(path);
    if raw_messages.is_empty() && !all {
        return None;
    }
    let journal = read_journal_messages(path);
    if raw_messages.is_empty() {
        return Some(SessionRecords {
            older_checkpoints,
            records: Vec::new(),
            journal_extras: journal.into_iter().map(|(_, msg)| msg).collect(),
        });
    }
    let mut parsed: Vec<ParsedMessage> =
        raw_messages.iter().filter_map(parse_message_object).collect();
    let before = parsed.len();
    append_uncheckpointed_journal_prompts(&mut parsed, checkpoint_seq, journal);
    let journal_extras = parsed.split_off(before);
    Some(SessionRecords { older_checkpoints, records: raw_messages, journal_extras })
}

type CheckpointGenerations = (Vec<Vec<Map<String, Value>>>, Vec<Map<String, Value>>, Option<u64>);

/// Read the newest checkpoint generation that holds at least one readable user
/// or assistant message, together with any older generations' raw message lists
/// (oldest first).
fn read_checkpoint_generations(session_dir: &Path) -> CheckpointGenerations {
    let generations_dir = session_dir.join("generations");
    let Ok(entries) = std::fs::read_dir(&generations_dir) else {
        return (Vec::new(), Vec::new(), None);
    };
    let mut dirs: Vec<PathBuf> =
        entries.flatten().map(|entry| entry.path()).filter(|path| path.is_dir()).collect();
    dirs.sort();
    let mut latest = None;
    let mut parsed_dirs: Vec<(usize, Vec<Map<String, Value>>)> = Vec::new();
    for (idx, dir) in dirs.iter().enumerate() {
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
        let objects: Vec<Map<String, Value>> =
            raw_messages.iter().filter_map(|m| m.as_object().cloned()).collect();
        if !objects.iter().any(|m| parse_message_object(m).is_some()) {
            continue;
        }
        let watermark = checkpoint_seq_watermark(&value);
        parsed_dirs.push((idx, objects.clone()));
        latest = Some((idx, objects, watermark));
    }
    let Some((latest_idx, latest_objects, watermark)) = latest else {
        return (Vec::new(), Vec::new(), None);
    };
    let older = parsed_dirs
        .into_iter()
        .filter(|(idx, _)| *idx < latest_idx)
        .map(|(_, objs)| objs)
        .collect();
    (older, latest_objects, watermark)
}

fn read_latest_checkpoint_messages(session_dir: &Path) -> (Vec<ParsedMessage>, Option<u64>) {
    let (_, raw, watermark) = read_checkpoint_generations(session_dir);
    let parsed = raw.iter().filter_map(parse_message_object).collect();
    (parsed, watermark)
}

fn read_journal_messages(session_dir: &Path) -> Vec<(Option<u64>, ParsedMessage)> {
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

        // Newer generation checkpoint deduplicates already-checkpointed journal
        // prompts and appends subsequent uncheckpointed journal prompts.
        let gen1 = dir.path().join("generations/0000000000000001");
        std::fs::create_dir_all(&gen1).unwrap();
        std::fs::write(
            gen1.join("checkpoint.json"),
            json!({
                "context": {
                    "messages": [
                        { "role": "user", "content": "hello from journal" },
                        { "role": "assistant", "content": "hi there" }
                    ]
                }
            })
            .to_string(),
        )
        .unwrap();

        let from_checkpoint = parse_session_path(dir.path());
        assert_eq!(from_checkpoint.len(), 2);
        assert_eq!(from_checkpoint[0].text_content.as_deref(), Some("hello from journal"));
        assert_eq!(from_checkpoint[1].text_content.as_deref(), Some("hi there"));

        // A later journal prompt recorded after the checkpoint is appended.
        std::fs::write(
            journal.join("0000000000000002.jsonl"),
            json!({
                "type": "command_reserved",
                "payload": {
                    "method": "turn/start",
                    "params": {
                        "clientUserMessageId": "m2",
                        "sessionId": "s1",
                        "message": "second task"
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let with_tail = parse_session_path(dir.path());
        assert_eq!(with_tail.len(), 3);
        assert_eq!(with_tail[0].text_content.as_deref(), Some("hello from journal"));
        assert_eq!(with_tail[1].text_content.as_deref(), Some("hi there"));
        assert_eq!(with_tail[2].text_content.as_deref(), Some("second task"));
    }

    #[test]
    fn resolve_session_dir_rejects_escape_and_contradictory_legacy_id() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(
            outside.join("messages.jsonl"),
            json!({ "role": "user", "content": "secret" }).to_string(),
        )
        .unwrap();

        let legacy = home.join("logs/session/session_20261219_abcdef12");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(
            legacy.join("meta.json"),
            json!({ "session_id": "abcdef12-0000-4000-8000-000000000002" }).to_string(),
        )
        .unwrap();
        std::fs::write(
            legacy.join("messages.jsonl"),
            json!({ "role": "user", "content": "legacy prompt" }).to_string(),
        )
        .unwrap();

        assert_eq!(resolve_session_dir(home, outside.to_str().unwrap()), None);
        assert_eq!(resolve_session_dir(home, "../outside"), None);
        assert_eq!(resolve_session_dir(home, "abcdef12-0000-4000-8000-000000000001"), None);
        assert_eq!(resolve_session_dir(home, "abcdef12-0000-4000-8000-000000000002"), Some(legacy));
        let msgs = parse_session_by_id(home, "abcdef12-0000-4000-8000-000000000002");
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].text_content.as_deref(), Some("legacy prompt"));
    }

    #[test]
    fn transcript_stamp_changes_when_nested_files_grow() {
        let dir = tempfile::tempdir().unwrap();
        let gen0 = dir.path().join("generations/0000000000000000");
        std::fs::create_dir_all(&gen0).unwrap();
        let ckpt = gen0.join("checkpoint.json");
        std::fs::write(&ckpt, r#"{"context":{"messages":[{"role":"user","content":"one"}]}}"#)
            .unwrap();
        let first = transcript_stamp(dir.path()).unwrap();

        std::fs::write(
            &ckpt,
            r#"{"context":{"messages":[{"role":"user","content":"one"},{"role":"user","content":"two"}]}}"#,
        )
        .unwrap();
        let second = transcript_stamp(dir.path()).unwrap();
        assert_ne!(first, second);
    }
}
