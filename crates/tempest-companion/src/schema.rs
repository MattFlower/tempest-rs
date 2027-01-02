//! The companion API as one JSON Schema document (`schema/v1.json`), and
//! the check that it only grows.

use schemars::generate::SchemaSettings;
use serde_json::{Map, Value, json};

use crate::api::{
    AgentHistory, AgentList, AgentScreen, ChallengeReply, CreateWorktreeRequest, ErrorReply, Event,
    Hello, InputReply, InterruptRequest, KeyRequest, LaunchOptions, LaunchRequest, Notice,
    NotificationKey, NotificationLog, Notifications, NotificationsRequest, PairReply, PairRequest,
    PairingCode, SeenReply, SeenRequest, SendRequest, SessionReply, SessionRequest, StartReply,
    StreamMessage, TerminalList, WorktreeList,
};

/// The whole `/v1` API: each request and reply type in `$defs`, and which
/// endpoint takes and returns which. `auth` says whether a session is
/// needed.
pub fn v1() -> Value {
    let mut generator = SchemaSettings::draft2020_12().into_generator();
    generator.subschema_for::<Hello>();
    generator.subschema_for::<WorktreeList>();
    generator.subschema_for::<AgentList>();
    generator.subschema_for::<TerminalList>();
    generator.subschema_for::<Event>();
    generator.subschema_for::<ErrorReply>();
    generator.subschema_for::<PairingCode>();
    generator.subschema_for::<PairRequest>();
    generator.subschema_for::<PairReply>();
    generator.subschema_for::<ChallengeReply>();
    generator.subschema_for::<SessionRequest>();
    generator.subschema_for::<SessionReply>();
    generator.subschema_for::<AgentScreen>();
    generator.subschema_for::<AgentHistory>();
    generator.subschema_for::<SendRequest>();
    generator.subschema_for::<KeyRequest>();
    generator.subschema_for::<InterruptRequest>();
    generator.subschema_for::<InputReply>();
    generator.subschema_for::<SeenRequest>();
    generator.subschema_for::<SeenReply>();
    generator.subschema_for::<StreamMessage>();
    generator.subschema_for::<LaunchOptions>();
    generator.subschema_for::<LaunchRequest>();
    generator.subschema_for::<CreateWorktreeRequest>();
    generator.subschema_for::<StartReply>();
    generator.subschema_for::<Notifications>();
    generator.subschema_for::<NotificationsRequest>();
    generator.subschema_for::<NotificationKey>();
    generator.subschema_for::<NotificationLog>();
    generator.subschema_for::<Notice>();
    let defs: Map<String, Value> = generator.take_definitions(true).into_iter().collect();
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "tempest-companion API v1",
        "description": "See docs/companion-api.md. Within v1 the API only grows. Clients ignore unknown fields, unknown event types and unknown enum values.",
        "x-endpoints": {
            "GET /v1/hello": { "reply": "#/$defs/Hello", "auth": false },
            "GET /v1/worktrees": { "reply": "#/$defs/WorktreeList", "auth": true },
            "GET /v1/agents": { "reply": "#/$defs/AgentList", "auth": true },
            "GET /v1/terminals": { "reply": "#/$defs/TerminalList", "auth": true },
            "GET /v1/events": {
                "websocket": true,
                "message": "#/$defs/Event",
                "query": { "epoch": "string", "since": "integer" },
                "auth": true,
            },
            "GET /v1/terminals/{id}/stream": {
                "websocket": true,
                "message": "#/$defs/StreamMessage",
                "binary": "from the daemon, the terminal's output; from the phone, bytes to type",
                "query": { "history": "integer" },
                "auth": true,
            },
            "GET /v1/agents/{id}/screen": {
                "query": { "since": "string" },
                "reply": "#/$defs/AgentScreen",
                "auth": true,
            },
            "GET /v1/agents/{id}/history": {
                "query": { "lines": "integer" },
                "reply": "#/$defs/AgentHistory",
                "auth": true,
            },
            "POST /v1/agents/{id}/send": {
                "request": "#/$defs/SendRequest",
                "reply": "#/$defs/InputReply",
                "auth": true,
            },
            "POST /v1/agents/{id}/keys": {
                "request": "#/$defs/KeyRequest",
                "reply": "#/$defs/InputReply",
                "auth": true,
            },
            "POST /v1/agents/{id}/interrupt": {
                "request": "#/$defs/InterruptRequest",
                "reply": "#/$defs/InputReply",
                "auth": true,
            },
            "POST /v1/agents/{id}/seen": {
                "request": "#/$defs/SeenRequest",
                "reply": "#/$defs/SeenReply",
                "auth": true,
            },
            "GET /v1/launch-options": { "reply": "#/$defs/LaunchOptions", "auth": true },
            "POST /v1/agents": {
                "request": "#/$defs/LaunchRequest",
                "reply": "#/$defs/StartReply",
                "auth": true,
            },
            "POST /v1/worktrees": {
                "request": "#/$defs/CreateWorktreeRequest",
                "reply": "#/$defs/StartReply",
                "auth": true,
            },
            "GET /v1/notifications": { "reply": "#/$defs/Notifications", "auth": true },
            "POST /v1/notifications": {
                "request": "#/$defs/NotificationsRequest",
                "reply": "#/$defs/Notifications",
                "auth": true,
            },
            "GET /v1/notifications/key": { "reply": "#/$defs/NotificationKey", "auth": true },
            "GET /v1/notifications/log": { "reply": "#/$defs/NotificationLog", "auth": true },
            "errors": { "reply": "#/$defs/ErrorReply" },
            "POST /v1/pair": {
                "request": "#/$defs/PairRequest",
                "reply": "#/$defs/PairReply",
                "auth": false,
            },
            "POST /v1/auth/challenge": { "reply": "#/$defs/ChallengeReply", "auth": false },
            "POST /v1/auth/session": {
                "request": "#/$defs/SessionRequest",
                "reply": "#/$defs/SessionReply",
                "auth": false,
            },
            "pairing QR code": { "content": "#/$defs/PairingCode" },
            "sealed text": { "content": "#/$defs/Notice" },
        },
        "$defs": defs,
    })
}

/// The schema as checked in: pretty, with a final newline.
pub fn v1_text() -> String {
    let mut text = serde_json::to_string_pretty(&v1()).expect("a schema is JSON");
    text.push('\n');
    text
}

/// Every way `current` fails to be a growth of `base`, as JSON pointers
/// with a reason. Empty when `current` only adds to `base`.
///
/// Every reply is read by phones that may be older than the daemon, so:
/// no definition, property, endpoint or enum value may go; no type may
/// change; no required property may become optional; no `$ref` may point
/// elsewhere. Adding any of these is fine.
pub fn growth_violations(base: &Value, current: &Value) -> Vec<String> {
    let mut found = Vec::new();
    compare(base, current, "", &mut found);
    found
}

fn compare(base: &Value, current: &Value, at: &str, found: &mut Vec<String>) {
    match (base, current) {
        (Value::Object(base), Value::Object(current)) => compare_objects(base, current, at, found),
        (Value::Array(base), Value::Array(current)) => {
            for (index, item) in base.iter().enumerate() {
                match current.get(index) {
                    Some(now) => compare(item, now, &format!("{at}/{index}"), found),
                    None => found.push(format!("{at}/{index}: removed")),
                }
            }
        }
        _ if base == current => {}
        _ => found.push(format!("{at}: changed from {base} to {current}")),
    }
}

/// Keys whose value is a set: the current one must hold all of the base's.
const SETS: &[&str] = &["required", "enum", "type"];
/// Keys that only describe, and may change freely.
const PROSE: &[&str] = &["description", "title", "$comment", "examples"];

fn compare_objects(
    base: &Map<String, Value>,
    current: &Map<String, Value>,
    at: &str,
    found: &mut Vec<String>,
) {
    for (key, base_value) in base {
        let here = format!("{at}/{key}");
        if PROSE.contains(&key.as_str()) {
            continue;
        }
        let Some(value) = current.get(key) else {
            found.push(format!("{here}: removed"));
            continue;
        };
        match key.as_str() {
            "type" => {
                // A type list may not change either way: a wider type
                // breaks a reader as surely as a narrower one.
                if as_set(base_value) != as_set(value) {
                    found.push(format!("{here}: changed from {base_value} to {value}"));
                }
            }
            key if SETS.contains(&key) => {
                let now = as_set(value);
                for item in as_set(base_value) {
                    if !now.contains(&item) {
                        found.push(format!("{here}: lost {item}"));
                    }
                }
            }
            // The variants of a tagged union, matched by their tag, not
            // their position, so new variants may go anywhere.
            "oneOf" | "anyOf" => compare_variants(base_value, value, &here, found),
            _ => compare(base_value, value, &here, found),
        }
    }
}

fn as_set(value: &Value) -> Vec<Value> {
    match value {
        Value::Array(items) => items.clone(),
        other => vec![other.clone()],
    }
}

/// What tells one variant from another: its `type` tag's constant, its
/// single enum value, or its `$ref`.
fn variant_key(variant: &Value) -> Option<String> {
    if let Some(tag) = variant.pointer("/properties/type/const") {
        return Some(format!("type={tag}"));
    }
    if let Some(Value::Array(values)) = variant.get("enum")
        && values.len() == 1
    {
        return Some(format!("enum={}", values[0]));
    }
    if let Some(constant) = variant.get("const") {
        return Some(format!("const={constant}"));
    }
    variant.get("$ref").map(|target| format!("ref={target}"))
}

fn compare_variants(base: &Value, current: &Value, at: &str, found: &mut Vec<String>) {
    let (Value::Array(base), Value::Array(current)) = (base, current) else {
        return compare(base, current, at, found);
    };
    for (index, variant) in base.iter().enumerate() {
        let matching = match variant_key(variant) {
            Some(key) => current.iter().find(|now| variant_key(now).as_ref() == Some(&key)),
            None => current.get(index),
        };
        match matching {
            Some(now) => compare(variant, now, &format!("{at}/{index}"), found),
            None => found.push(format!("{at}/{index}: variant removed")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn growth_is_allowed_and_anything_else_is_not() {
        let base = json!({
            "$defs": {
                "A": {
                    "type": "object",
                    "required": ["x"],
                    "properties": {
                        "x": { "type": "string" },
                        "s": { "type": "string", "enum": ["a", "b"] },
                        "e": { "oneOf": [
                            { "properties": { "type": { "const": "one" } } },
                            { "properties": { "type": { "const": "two" } } },
                        ] },
                    },
                    "description": "old words",
                },
            },
        });
        let mut grown = base.clone();
        grown["$defs"]["A"]["properties"]["y"] = json!({ "type": "integer" });
        grown["$defs"]["A"]["properties"]["s"]["enum"] = json!(["a", "b", "c"]);
        grown["$defs"]["A"]["properties"]["e"]["oneOf"] = json!([
            { "properties": { "type": { "const": "zero" } } },
            { "properties": { "type": { "const": "two" } } },
            { "properties": { "type": { "const": "one" } } },
        ]);
        grown["$defs"]["A"]["description"] = json!("new words");
        grown["$defs"]["B"] = json!({ "type": "object" });
        assert_eq!(growth_violations(&base, &grown), Vec::<String>::new());

        let broken = |change: &dyn Fn(&mut Value)| {
            let mut schema = base.clone();
            change(&mut schema);
            growth_violations(&base, &schema)
        };
        assert!(!broken(&|s| drop(s["$defs"].as_object_mut().unwrap().remove("A"))).is_empty());
        assert!(
            !broken(&|s| drop(s["$defs"]["A"]["properties"].as_object_mut().unwrap().remove("x")))
                .is_empty()
        );
        assert!(
            !broken(&|s| s["$defs"]["A"]["properties"]["x"]["type"] = json!("integer")).is_empty()
        );
        assert!(
            !broken(&|s| s["$defs"]["A"]["properties"]["x"]["type"] = json!(["string", "null"]))
                .is_empty()
        );
        assert!(!broken(&|s| s["$defs"]["A"]["required"] = json!([])).is_empty());
        assert!(!broken(&|s| s["$defs"]["A"]["properties"]["s"]["enum"] = json!(["a"])).is_empty());
        assert!(
            !broken(&|s| s["$defs"]["A"]["properties"]["e"]["oneOf"] =
                json!([{ "properties": { "type": { "const": "two" } } }]))
            .is_empty()
        );
    }
}
