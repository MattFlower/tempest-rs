//! Reading a Pi session file into an [`Accumulator`].

use serde_json::{Map, Value};

use super::accumulator::{Accumulator, ContextKey, as_object, flatten_text, length};

/// What an image is counted as, in characters.
const IMAGE_CHARS: usize = 6000;

fn number(value: Option<&Value>) -> u64 {
    value.and_then(Value::as_f64).filter(|n| n.is_finite() && *n > 0.0).map_or(0, |n| n as u64)
}

/// Parse an ISO-8601 timestamp (e.g. `2026-12-04T11:00:00Z` or with an
/// explicit offset) as milliseconds since the UNIX epoch. Self-contained so
/// `tempest-history` stays independent of `tempest_core::time`.
fn parse_iso8601(text: &str) -> Option<i64> {
    let text = text.trim();
    let (date, time) = match text.split_once(['T', 't', ' ']) {
        Some((date, time)) => (date, Some(time)),
        None => (text, None),
    };
    let mut date_parts = date.splitn(3, '-').map(|part| part.parse::<i64>().ok());
    let (year, month, day) = (date_parts.next()??, date_parts.next()??, date_parts.next()??);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || date.len() != 10 {
        return None;
    }
    let shifted_year = if month <= 2 { year - 1 } else { year };
    let era = shifted_year.div_euclid(400);
    let year_of_era = shifted_year.rem_euclid(400);
    let shifted_month = (month + 9) % 12;
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;

    let mut ms = days * 86_400_000;
    if let Some(time) = time {
        let zone_at = time.find(['Z', 'z', '+', '-']).unwrap_or(time.len());
        let (clock, zone) = time.split_at(zone_at);
        let (clock, fraction) = clock.split_once('.').unwrap_or((clock, ""));
        let mut clock_parts = clock.splitn(3, ':').map(|part| part.parse::<i64>().ok());
        let (hour, minute) = (clock_parts.next()??, clock_parts.next()??);
        let second = clock_parts.next().unwrap_or(Some(0))?;
        if !(0..=24).contains(&hour) || !(0..60).contains(&minute) || !(0..=60).contains(&second) {
            return None;
        }
        let digits: String = fraction.chars().chain("000".chars()).take(3).collect();
        let millis = if fraction.is_empty() { 0 } else { digits.parse::<i64>().ok()? };
        ms += ((hour * 60 + minute) * 60 + second) * 1000 + millis;
        if zone.len() > 1 {
            let sign = if zone.starts_with('-') { -1 } else { 1 };
            let digits: String = zone[1..].chars().filter(char::is_ascii_digit).collect();
            if digits.len() != 4 && digits.len() != 2 {
                return None;
            }
            let hours = digits[..2].parse::<i64>().ok()?;
            let minutes = digits.get(2..4).map_or(Some(0), |m| m.parse::<i64>().ok())?;
            ms -= sign * (hours * 60 + minutes) * 60_000;
        }
    }
    Some(ms)
}

fn parse_timestamp_ms(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::String(text) => parse_iso8601(text),
        Value::Number(num) => num.as_i64(),
        _ => None,
    }
}

/// Take in one record of a Pi JSONL session file.
pub fn ingest(acc: &mut Accumulator, record: &Value) {
    let Some(object) = record.as_object() else {
        return;
    };
    let text = |key: &str| object.get(key).and_then(Value::as_str).filter(|text| !text.is_empty());
    match text("type") {
        Some("session") => {
            if let Some(cwd) = text("cwd") {
                acc.cwd = Some(cwd.to_owned());
            }
            // A forked/branched session (`createBranchedSession`) records
            // `parentSession` and copies parent history from before the header
            // timestamp. Only tool results at or after the fork timestamp are
            // attributed as PRs opened by this child session.
            if text("parentSession").is_some() {
                let cutoff = parse_timestamp_ms(object.get("timestamp")).unwrap_or(i64::MAX);
                acc.pi_parent_cutoff_ms = Some(cutoff);
            }
        }
        Some("compaction") => acc.compacted(),
        Some("message") => {
            let Some(inner) = object.get("message").and_then(Value::as_object) else {
                return;
            };
            let timestamp = text("timestamp");
            let entry_ms = parse_timestamp_ms(object.get("timestamp"))
                .or_else(|| parse_timestamp_ms(inner.get("timestamp")));
            let from_parent =
                acc.pi_parent_cutoff_ms.is_some_and(|cutoff| entry_ms.is_none_or(|ms| ms < cutoff));
            match inner.get("role").and_then(Value::as_str) {
                Some("user") => user(acc, inner),
                Some("assistant") => assistant(acc, inner, timestamp),
                Some("toolResult") => tool_result(acc, inner, from_parent),
                _ => {}
            }
        }
        _ => {}
    }
}

fn user(acc: &mut Accumulator, inner: &Map<String, Value>) {
    let Some(content) = inner.get("content") else {
        acc.turns += 1;
        return;
    };
    if let Some(text) = content.as_str() {
        acc.add_chars(ContextKey::User, length(text));
        acc.turns += 1;
        return;
    }
    let mut counted = false;
    for block in content.as_array().into_iter().flatten() {
        match block["type"].as_str() {
            Some("text") => {
                if let Some(text) = block["text"].as_str() {
                    acc.add_chars(ContextKey::User, length(text));
                    counted = true;
                }
            }
            Some("image") => {
                acc.add_chars(ContextKey::User, IMAGE_CHARS);
                counted = true;
            }
            _ => {}
        }
    }
    if counted || content.as_array().is_none() {
        acc.turns += 1;
    }
}

fn normalize_tool_input(name: &str, raw: Option<&Value>) -> Value {
    let mut map = match raw {
        Some(Value::Object(obj)) => obj.clone(),
        Some(other) => as_object(other).unwrap_or_default(),
        None => Map::new(),
    };
    if name.eq_ignore_ascii_case("edit") {
        if !map.contains_key("old_string")
            && !map.contains_key("old_str")
            && let Some(old) = map.get("oldText").cloned()
        {
            map.insert("old_string".to_owned(), old);
        }
        if !map.contains_key("new_string")
            && !map.contains_key("new_str")
            && let Some(new) = map.get("newText").cloned()
        {
            map.insert("new_string".to_owned(), new);
        }
    }
    Value::Object(map)
}

fn assistant(acc: &mut Accumulator, inner: &Map<String, Value>, timestamp: Option<&str>) {
    if let Some(model) =
        inner.get("model").and_then(Value::as_str).filter(|model| !model.is_empty())
    {
        acc.model = Some(model.to_owned());
    }
    if let Some(usage) = inner.get("usage").and_then(Value::as_object) {
        let used = number(usage.get("totalTokens")).max(
            ["input", "output", "cacheRead", "cacheWrite"]
                .iter()
                .map(|key| number(usage.get(*key)))
                .fold(0, u64::saturating_add),
        );
        if used > 0 {
            acc.used_tokens = Some(used);
        }
    }
    let Some(content) = inner.get("content") else {
        return;
    };
    if let Some(text) = content.as_str() {
        acc.add_chars(ContextKey::Assistant, length(text));
        return;
    }
    for block in content.as_array().into_iter().flatten() {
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
            Some("toolCall") => {
                let Some(name) = block["name"]
                    .as_str()
                    .or_else(|| block["toolName"].as_str())
                    .filter(|name| !name.is_empty())
                else {
                    continue;
                };
                let id = block["id"]
                    .as_str()
                    .or_else(|| block["toolCallId"].as_str())
                    .filter(|id| !id.is_empty());
                let input = normalize_tool_input(
                    name,
                    block.get("arguments").or_else(|| block.get("args")),
                );
                acc.add_chars(ContextKey::ToolCalls, length(name) + length(&input.to_string()));
                acc.tool_call(id, name, &input, timestamp);
            }
            _ => {}
        }
    }
}

fn tool_result(acc: &mut Accumulator, inner: &Map<String, Value>, from_parent: bool) {
    let text = inner.get("content").map(flatten_text).unwrap_or_default();
    acc.add_chars(ContextKey::ToolResults, length(&text));
    if let Some(blocks) = inner.get("content").and_then(Value::as_array) {
        for _ in blocks.iter().filter(|block| block["type"].as_str() == Some("image")) {
            acc.add_chars(ContextKey::ToolResults, IMAGE_CHARS);
        }
    }
    let id = inner
        .get("toolCallId")
        .or_else(|| inner.get("tool_call_id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    let is_error = from_parent
        || inner.get("isError").or_else(|| inner.get("is_error")).and_then(Value::as_bool)
            == Some(true);
    acc.tool_result_with_error(id, &text, is_error);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn records_opened_prs_from_tool_results_and_ignores_mentions_and_errors() {
        let mut acc = Accumulator::default();
        for record in [
            json!({"type": "session", "cwd": "/ws"}),
            json!({"type": "message", "message": {"role": "user", "content": "Open a PR"}}),
            // Mentioning a PR in assistant prose or reading it via `gh pr view` does not count.
            json!({"type": "message", "timestamp": "t1", "message": {"role": "assistant", "content": [
                {"type": "text", "text": "See https://github.com/o/r/pull/1"},
                {"type": "toolCall", "id": "c1", "name": "bash", "arguments": {"command": "gh pr view 2"}},
                {"type": "toolCall", "id": "c2", "name": "bash", "arguments": {"command": "gh pr create --fill"}},
                {"type": "toolCall", "id": "c3", "name": "bash", "arguments": {"command": "gh pr create --fill"}},
                {"type": "toolCall", "id": "c4", "name": "edit", "arguments": {"path": "a.rs", "oldText": "a", "newText": "a\nb"}},
            ]}}),
            json!({"type": "message", "message": {
                "role": "toolResult",
                "toolCallId": "c1",
                "toolName": "bash",
                "content": [{"type": "text", "text": "https://github.com/o/r/pull/2\n"}],
                "isError": false
            }}),
            json!({"type": "message", "message": {
                "role": "toolResult",
                "toolCallId": "c2",
                "toolName": "bash",
                "content": [{"type": "text", "text": "https://github.com/o/r/pull/3\n"}],
                "isError": false
            }}),
            // Failed `gh pr create` printing an existing PR URL does not count.
            json!({"type": "message", "message": {
                "role": "toolResult",
                "toolCallId": "c3",
                "toolName": "bash",
                "content": [{"type": "text", "text": "a pull request already exists:\nhttps://github.com/o/r/pull/4\n"}],
                "isError": true
            }}),
        ] {
            ingest(&mut acc, &record);
        }
        let urls: Vec<&str> = acc.pull_requests.keys().map(String::as_str).collect();
        assert_eq!(urls, ["https://github.com/o/r/pull/3"]);
        assert_eq!(acc.cwd.as_deref(), Some("/ws"));
        assert_eq!(acc.turns, 1);
        assert_eq!(acc.tool_calls, 4);
        assert_eq!(acc.files["/ws/a.rs"].added, 2);
        assert_eq!(acc.files["/ws/a.rs"].removed, 1);
    }

    #[test]
    fn forked_pi_session_does_not_claim_prs_copied_from_parent() {
        let mut acc = Accumulator::default();
        for record in [
            json!({
                "type": "session",
                "id": "child-1",
                "timestamp": "2026-12-04T11:00:00Z",
                "cwd": "/ws",
                "parentSession": "/pi/parent.jsonl"
            }),
            // Copied from parent before fork time -> must NOT be credited.
            json!({"type": "message", "timestamp": "2026-12-04T10:00:00Z", "message": {"role": "assistant", "content": [
                {"type": "toolCall", "id": "p1", "name": "bash", "arguments": {"command": "gh pr create --fill"}}
            ]}}),
            json!({"type": "message", "timestamp": "2026-12-04T10:00:05Z", "message": {
                "role": "toolResult", "toolCallId": "p1", "toolName": "bash",
                "content": [{"type": "text", "text": "https://github.com/o/r/pull/1\n"}],
                "isError": false
            }}),
            // Opened by the child session itself after fork time -> credited.
            json!({"type": "message", "timestamp": "2026-12-04T11:05:00Z", "message": {"role": "assistant", "content": [
                {"type": "toolCall", "id": "c1", "name": "bash", "arguments": {"command": "gh pr create --fill"}}
            ]}}),
            json!({"type": "message", "timestamp": "2026-12-04T11:05:05Z", "message": {
                "role": "toolResult", "toolCallId": "c1", "toolName": "bash",
                "content": [{"type": "text", "text": "https://github.com/o/r/pull/2\n"}],
                "isError": false
            }}),
        ] {
            ingest(&mut acc, &record);
        }
        let urls: Vec<&str> = acc.pull_requests.keys().map(String::as_str).collect();
        assert_eq!(urls, ["https://github.com/o/r/pull/2"]);
    }
}
