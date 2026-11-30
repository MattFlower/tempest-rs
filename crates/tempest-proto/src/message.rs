//! The JSON messages carried in [`crate::frame::FRAME_JSON`] frames.
//!
//! FROZEN CORE, relied on by every Tempest to list and stop any daemon:
//! the requests `hello`, `list`, `kill` and `shutdown`; in responses `ok`
//! and `error`, `protocol` and `terminals` of `hello`, `terminals` of
//! `list`, `remaining` of `shutdown`; and of each terminal descriptor `id`,
//! `pid`, `startedAt`, and in `meta` the optional `kind`, `label` and
//! `workspacePath`. Everything else is governed by `PROTOCOL_VERSION`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What the daemon does with its terminals when its last client goes away.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DisconnectPolicy {
    Kill,
    Keep,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalDescriptor {
    pub id: String,
    pub pid: u32,
    #[serde(default)]
    pub cols: u16,
    #[serde(default)]
    pub rows: u16,
    /// Sequence number of the newest output chunk.
    #[serde(default)]
    pub seq: u32,
    #[serde(default)]
    pub started_at: String,
    /// Owned by the app; the daemon only stores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientInfo {
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum Request {
    #[serde(rename_all = "camelCase")]
    Hello {
        protocol: u32,
        token: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client: Option<ClientInfo>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_disconnect: Option<DisconnectPolicy>,
    },
    List,
    Kill {
        id: String,
    },
    #[serde(rename_all = "camelCase")]
    Shutdown {
        kill_all: bool,
    },
    Spawn {
        id: String,
        command: Vec<String>,
        cwd: String,
        /// The child's whole environment; nothing is inherited.
        env: BTreeMap<String, String>,
        cols: u16,
        rows: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        meta: Option<Value>,
    },
    Attach {
        id: String,
    },
    Resize {
        id: String,
        cols: u16,
        rows: u16,
    },
    SetMeta {
        id: String,
        meta: Value,
    },
    /// Where the app's MCP server is, so the daemon's front door can
    /// forward to it. Forgotten when this client disconnects.
    McpUpstream {
        port: u16,
        token: String,
    },
    /// Every retained hook event numbered above `after`.
    Hooks {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<u64>,
    },
    /// Add an event of the app's own to the hook journal.
    HookNote {
        payload: String,
    },
    /// The app has applied every replayed hook event up to `upTo`.
    #[serde(rename_all = "camelCase")]
    HooksSeen {
        up_to: u64,
    },
}

/// A request as sent: tagged `t: "req"`, with an id if a response is wanted.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RequestEnvelope {
    pub t: RequestTag,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rid: Option<u32>,
    #[serde(flatten)]
    pub request: Request,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RequestTag {
    #[serde(rename = "req")]
    Req,
}

impl RequestEnvelope {
    pub fn new(rid: Option<u32>, request: Request) -> Self {
        Self {
            t: RequestTag::Req,
            rid,
            request,
        }
    }
}

/// A response: `ok`, an optional `error`, and fields that depend on the request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub rid: u32,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(flatten)]
    pub fields: serde_json::Map<String, Value>,
}

/// A hook event as kept in the daemon's journal.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JournaledHookEvent {
    pub n: u64,
    /// The hook's JSON text, unparsed.
    pub payload: String,
    /// False when no app was receiving hook events at the time. Absent
    /// means unknown, to be treated as true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attended: Option<bool>,
    /// Earlier events for the same process were dropped from the journal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_lost: Option<bool>,
}

/// Something the daemon tells clients unprompted.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "ev", rename_all = "camelCase")]
pub enum Event {
    Exit { id: String, code: i32 },
    Hook { n: u64, payload: String },
}

/// Any JSON message, told apart by its `t` field.
#[derive(Clone, Debug, PartialEq)]
pub enum Message {
    Request(RequestEnvelope),
    Response(Response),
    Event(Event),
}

impl Message {
    /// Read a decoded JSON frame. `None` for a message this version does
    /// not understand, which is ignored.
    pub fn from_value(value: Value) -> Option<Message> {
        match value.get("t")?.as_str()? {
            "req" => serde_json::from_value(value).ok().map(Message::Request),
            "res" => serde_json::from_value(value).ok().map(Message::Response),
            "ev" => serde_json::from_value(value).ok().map(Message::Event),
            _ => None,
        }
    }
}

/// An event, tagged for the wire.
pub fn event_value(event: &Event) -> Value {
    let mut value = serde_json::to_value(event).expect("events serialize");
    value["t"] = Value::from("ev");
    value
}

/// A response, tagged for the wire.
pub fn response_value(rid: u32, ok: bool, error: Option<String>, fields: Value) -> Value {
    let mut value = match fields {
        Value::Object(fields) => Value::Object(fields),
        _ => Value::Object(Default::default()),
    };
    value["t"] = Value::from("res");
    value["rid"] = Value::from(rid);
    value["ok"] = Value::from(ok);
    if let Some(error) = error {
        value["error"] = Value::from(error);
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request(value: Value) -> Request {
        match Message::from_value(value).expect("a request") {
            Message::Request(envelope) => envelope.request,
            other => panic!("not a request: {other:?}"),
        }
    }

    #[test]
    fn the_frozen_requests_keep_their_shape() {
        let hello = RequestEnvelope::new(
            Some(1),
            Request::Hello {
                protocol: 1,
                token: "secret".into(),
                client: Some(ClientInfo {
                    pid: 42,
                    version: None,
                }),
                on_disconnect: Some(DisconnectPolicy::Keep),
            },
        );
        assert_eq!(
            serde_json::to_value(&hello).unwrap(),
            json!({ "t": "req", "rid": 1, "op": "hello", "protocol": 1, "token": "secret",
                    "client": { "pid": 42 }, "onDisconnect": "keep" })
        );
        let wire = |request| serde_json::to_value(RequestEnvelope::new(None, request)).unwrap();
        assert_eq!(wire(Request::List), json!({ "t": "req", "op": "list" }));
        assert_eq!(
            wire(Request::Kill { id: "a".into() }),
            json!({ "t": "req", "op": "kill", "id": "a" })
        );
        assert_eq!(
            wire(Request::Shutdown { kill_all: true }),
            json!({ "t": "req", "op": "shutdown", "killAll": true })
        );
    }

    #[test]
    fn requests_from_tempest2_are_understood() {
        assert_eq!(
            request(
                json!({ "t": "req", "rid": 3, "op": "spawn", "id": "t1", "command": ["/bin/sh", "-c", "true"],
                            "cwd": "/tmp", "env": { "A": "1" }, "cols": 80, "rows": 24, "meta": { "kind": "shell" } })
            ),
            Request::Spawn {
                id: "t1".into(),
                command: vec!["/bin/sh".into(), "-c".into(), "true".into()],
                cwd: "/tmp".into(),
                env: BTreeMap::from([("A".to_owned(), "1".to_owned())]),
                cols: 80,
                rows: 24,
                meta: Some(json!({ "kind": "shell" })),
            }
        );
        assert_eq!(
            request(json!({ "t": "req", "op": "hooksSeen", "upTo": 9 })),
            Request::HooksSeen { up_to: 9 }
        );
        assert_eq!(
            request(json!({ "t": "req", "op": "hooks" })),
            Request::Hooks { after: None }
        );
        assert_eq!(
            request(json!({ "t": "req", "op": "mcpUpstream", "port": 5000, "token": "x" })),
            Request::McpUpstream {
                port: 5000,
                token: "x".into()
            }
        );
        assert_eq!(
            request(json!({ "t": "req", "op": "setMeta", "id": "t", "meta": null })),
            Request::SetMeta {
                id: "t".into(),
                meta: Value::Null
            }
        );
        // An op from a newer version is not a message this one can act on.
        assert_eq!(
            Message::from_value(json!({ "t": "req", "op": "teleport" })),
            None
        );
        assert_eq!(Message::from_value(json!({ "t": "???" })), None);
    }

    #[test]
    fn responses_and_events() {
        let value = response_value(7, true, None, json!({ "protocol": 1, "terminals": [] }));
        assert_eq!(
            value,
            json!({ "t": "res", "rid": 7, "ok": true, "protocol": 1, "terminals": [] })
        );
        let Some(Message::Response(response)) = Message::from_value(value) else {
            panic!()
        };
        assert!(response.ok);
        assert_eq!(response.fields["protocol"], 1);

        let failed = response_value(8, false, Some("unauthorized".into()), Value::Null);
        assert_eq!(
            failed,
            json!({ "t": "res", "rid": 8, "ok": false, "error": "unauthorized" })
        );

        let exit = event_value(&Event::Exit {
            id: "a".into(),
            code: 3,
        });
        assert_eq!(
            exit,
            json!({ "t": "ev", "ev": "exit", "id": "a", "code": 3 })
        );
        assert_eq!(
            Message::from_value(exit),
            Some(Message::Event(Event::Exit {
                id: "a".into(),
                code: 3
            }))
        );
        let hook = event_value(&Event::Hook {
            n: 5,
            payload: "{}".into(),
        });
        assert_eq!(
            hook,
            json!({ "t": "ev", "ev": "hook", "n": 5, "payload": "{}" })
        );
    }

    #[test]
    fn descriptors_keep_the_frozen_fields() {
        let descriptor = TerminalDescriptor {
            id: "t1".into(),
            pid: 99,
            cols: 80,
            rows: 24,
            seq: 4,
            started_at: "2026-11-30T00:00:00.000Z".into(),
            meta: Some(json!({ "kind": "claude", "label": "Claude", "workspacePath": "/ws" })),
        };
        let value = serde_json::to_value(&descriptor).unwrap();
        assert_eq!(value["id"], "t1");
        assert_eq!(value["pid"], 99);
        assert_eq!(value["startedAt"], "2026-11-30T00:00:00.000Z");
        assert_eq!(value["meta"]["workspacePath"], "/ws");
        // A descriptor from some other version needs only the frozen fields.
        let minimal: TerminalDescriptor =
            serde_json::from_value(json!({ "id": "x", "pid": 1, "startedAt": "", "future": true }))
                .unwrap();
        assert_eq!(
            (minimal.id.as_str(), minimal.pid, minimal.meta),
            ("x", 1, None)
        );
    }
}
