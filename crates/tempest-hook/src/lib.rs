//! What `tempest-hook` does with a hook event, apart from the I/O.
//!
//! Coding agents run this helper from their hook configuration. It turns
//! each event into a status report for herdr-core, which hosts the agent's
//! terminal: an OSC 7501 sequence written to the terminal. Core records it
//! with a turn counter, so the app can show what every agent is doing, and
//! can catch up on what happened while it was closed.

use serde_json::Value;

/// A status to report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    /// idle, working, done, blocked, or clear.
    pub state: &'static str,
    /// Why it is blocked.
    pub kind: Option<&'static str>,
}

/// Snapshot of what herdr-core currently knows about this terminal.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TerminalSnapshot {
    /// Current `tempest.session` label on the terminal, if set.
    pub session_id: Option<String>,
    /// Current reported state (`idle`, `working`, `done`, `blocked`, `error`).
    pub state: Option<String>,
}

/// Extract the current session id and reported state from a herdr-core
/// `terminal.get` JSON-RPC response, matching `HcTerminal::reported_state`.
pub fn terminal_snapshot_from_rpc(response: &Value) -> Option<TerminalSnapshot> {
    let result = response.get("result").and_then(Value::as_object)?;
    let labels = result.get("labels").and_then(Value::as_object);
    let label = |key: &str| {
        labels.and_then(|map| map.get(key)).and_then(Value::as_str).filter(|s| !s.is_empty())
    };
    let session_id = label("tempest.session").map(str::to_owned);
    let own_state = result
        .get("status")
        .and_then(|status| status.get("state"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let status_ms = result.get("status_ms").and_then(Value::as_u64).unwrap_or(0);
    let labelled = label("tempest.status").and_then(|raw| {
        let state = raw.split_once(':').map_or(raw, |(state, _)| state);
        let at = label("tempest.status-at").and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        (!state.is_empty()).then_some((at, state))
    });
    let state = match labelled {
        Some((at, state)) if own_state.is_none() || at > status_ms => Some(state.to_owned()),
        _ => own_state.map(str::to_owned),
    };
    Some(TerminalSnapshot { session_id, state })
}

/// Result of querying herdr-core for the terminal's current state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SnapshotLookup {
    /// Not running inside a herdr-core terminal (`HC_TERMINAL_SOCKET` or
    /// `HC_TERMINAL_ID` is unset).
    NotHosted,
    /// Successfully read the terminal's current session id and state.
    Known(TerminalSnapshot),
    /// Running inside a herdr-core terminal, but `terminal.get` failed or timed out.
    Unavailable,
}

/// The session/conversation id carried by a hook payload, if any.
pub fn payload_session_id(payload: &Value) -> Option<&str> {
    ["session_id", "sessionId", "conversationId"]
        .iter()
        .find_map(|key| payload.get(*key)?.as_str().filter(|s| !s.is_empty()))
}

/// Whether `payload` carries an explicit marker identifying it as a child
/// subagent rather than the terminal's main conversation.
pub fn payload_is_explicit_subagent(payload: &Value) -> bool {
    let Some(obj) = payload.as_object() else {
        return false;
    };
    obj.get("isSubagent").and_then(Value::as_bool) == Some(true)
        || obj.get("subagent").and_then(Value::as_bool) == Some(true)
        || obj.get("parentConversationId").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
}

/// Whether a Mistral Vibe payload carries a non-empty `parent_session_id`.
/// Both child subagents and user-forked sessions set `parent_session_id`.
pub fn payload_has_vibe_parent(payload: &Value) -> bool {
    payload
        .as_object()
        .and_then(|obj| obj.get("parent_session_id"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
}

/// Whether a Mistral Vibe hook event belongs to a child subagent rather than
/// the terminal's main (or forked main) session.
///
/// User forks carry `parent_session_id` too (`session_start` with
/// `source: "fork"`, followed by normal session events under the fork's own
/// `session_id`). Accept explicit fork starts unconditionally, accept explicit
/// `session_start` resumes (`source: "resume"`) when the terminal is not
/// actively `working` or `blocked`, accept events when no session has been
/// recorded yet, and accept events whose `session_id` already matches the
/// terminal's recorded session. Drop all other events carrying a
/// `parent_session_id` from a different session (whether the main session is
/// `working`, `blocked`, `done`, or `idle`), and fail closed when hosted
/// snapshot lookup is unavailable or unhosted.
pub fn is_vibe_subagent(
    event_type: &str,
    agent: &str,
    payload: &Value,
    lookup: &SnapshotLookup,
) -> bool {
    if agent != "vibe" {
        return false;
    }
    if payload_is_explicit_subagent(payload) {
        return true;
    }
    if !payload_has_vibe_parent(payload) {
        return false;
    }
    let source = payload.get("source").and_then(Value::as_str);
    if event_type == "session_start" && source == Some("fork") {
        return false;
    }
    let snapshot = match lookup {
        SnapshotLookup::NotHosted | SnapshotLookup::Unavailable => return true,
        SnapshotLookup::Known(snapshot) => snapshot,
    };
    let Some(incoming) = payload_session_id(payload) else {
        return true;
    };
    let Some(current_session) = snapshot.session_id.as_deref() else {
        return false;
    };
    if incoming == current_session {
        return false;
    }
    if event_type == "session_start"
        && source == Some("resume")
        && !matches!(snapshot.state.as_deref(), Some("working" | "blocked"))
    {
        return false;
    }
    true
}

/// Whether an Antigravity hook event belongs to a child subagent or background
/// worker conversation rather than the terminal's main conversation.
///
/// While the main conversation is `working` (including while waiting for
/// subagents, workflows, or swarm workers), hooks from a different
/// `conversationId` must be ignored so they neither flip the activity indicator
/// nor overwrite `tempest.session`. Once the terminal is `idle` or `done`, a
/// new `conversationId` is accepted so `/new` or `/resume` switches normally.
///
/// When running inside herdr-core and the snapshot lookup fails
/// (`SnapshotLookup::Unavailable`), events carrying a conversation id fail
/// closed so a transient lookup error cannot let a child conversation write
/// `done` directly to `/dev/tty`.
pub fn is_foreign_antigravity_conversation(
    agent: &str,
    payload: &Value,
    lookup: &SnapshotLookup,
) -> bool {
    if agent != "antigravity" {
        return false;
    }
    if payload_is_explicit_subagent(payload) {
        return true;
    }
    let Some(incoming) = payload_session_id(payload) else {
        return false;
    };
    let snapshot = match lookup {
        SnapshotLookup::NotHosted => return false,
        SnapshotLookup::Unavailable => return true,
        SnapshotLookup::Known(snapshot) => snapshot,
    };
    let Some(current_session) = snapshot.session_id.as_deref() else {
        return false;
    };
    snapshot.state.as_deref() == Some("working") && incoming != current_session
}

/// Whether an Antigravity `Stop` payload says background tasks, commands, or
/// subagents are still running.
///
/// Antigravity encodes hook payloads with camelCase protojson, where a `false`
/// boolean may be emitted as `"fullyIdle": false` or omitted altogether when
/// the rest of the `Stop` envelope (`terminationReason`, `hookEventName`,
/// `executionNum`, `continuationActive`) is populated. An empty or
/// unstructured payload falls back to done.
pub fn antigravity_stop_has_background_work(payload: &Value) -> bool {
    let Some(obj) = payload.as_object() else {
        return false;
    };
    match obj.get("fullyIdle").and_then(Value::as_bool) {
        Some(true) => false,
        Some(false) => true,
        None => {
            obj.contains_key("terminationReason")
                || obj.get("hookEventName").and_then(Value::as_str) == Some("Stop")
                || obj.contains_key("executionNum")
                || obj.contains_key("continuationActive")
        }
    }
}

/// The status an event means, or `None` for events that change nothing.
///
/// - A prompt or a tool call: the agent is working.
/// - A permission request or prompt: it is blocked on the user.
/// - A stop: the turn is done.
/// - Session start and the idle notification: idle.
/// - Session end: the status is cleared.
pub fn report_for(event_type: &str) -> Option<Report> {
    let report = |state, kind| Some(Report { state, kind });
    match event_type {
        // The last two are Codex's: the only signs that a permission prompt
        // is over, whether the tool was approved or denied.
        "user_prompt" | "pre_tool_use" | "post_tool_use" | "model_request" => {
            report("working", None)
        }
        "permission_request" | "permission_prompt" => report("blocked", Some("permission")),
        "stop" => report("done", None),
        "session_start" | "idle_prompt" => report("idle", None),
        "session_end" => report("clear", None),
        _ => None,
    }
}

/// The status report and event label for a hook invocation, accounting for
/// agent-specific payload fields.
///
/// For Antigravity `Stop` hooks, when background tasks or subagents are still
/// active (`fullyIdle` is `false` or omitted in a populated protojson `Stop`
/// payload), the main session is only yielding while subprocesses continue
/// working, so the terminal stays `working` instead of reporting `done`.
pub fn report_for_event<'a>(
    event_type: &'a str,
    agent: &str,
    payload: &Value,
) -> Option<(Report, &'a str)> {
    if agent == "antigravity"
        && event_type == "stop"
        && antigravity_stop_has_background_work(payload)
    {
        return Some((Report { state: "working", kind: None }, "background_tasks"));
    }
    if agent == "vibe" && event_type == "notification" {
        return match payload.get("notification_type").and_then(Value::as_str) {
            Some("approval_requested") => {
                Some((Report { state: "blocked", kind: Some("permission") }, "permission_prompt"))
            }
            Some("question_asked") => {
                Some((Report { state: "blocked", kind: Some("permission") }, "question_asked"))
            }
            Some("turn_failed") => Some((Report { state: "done", kind: None }, "turn_failed")),
            _ => None,
        };
    }
    report_for(event_type).map(|report| (report, event_type))
}

/// Standard base64, which the protocol uses for free-text fields.
pub fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (chunk[0] as u32) << 16
            | (*chunk.get(1).unwrap_or(&0) as u32) << 8
            | *chunk.get(2).unwrap_or(&0) as u32;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { ALPHABET[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { ALPHABET[n as usize & 63] as char } else { '=' });
    }
    out
}

/// The OSC 7501 sequence for a report. `agent` goes in `app`; the event
/// type goes in `msg`, so the app can tell a prompt from a tool call.
pub fn osc_7501(report: &Report, agent: &str, event_type: &str) -> String {
    let mut fields = vec![format!("state={}", report.state)];
    if let Some(kind) = report.kind {
        fields.push(format!("kind={kind}"));
    }
    if report.state != "clear" {
        // Field values are separated by colons; an agent name never has one.
        if !agent.is_empty() && !agent.contains(':') {
            fields.push(format!("app={agent}"));
        }
        fields.push(format!("msg={}", base64(event_type.as_bytes())));
    }
    format!("\x1b]7501;{}\x1b\\", fields.join(":"))
}

/// Details worth keeping with the terminal, as labels: the agent's session
/// id and transcript, which is what a later resume needs.
pub fn labels_for(payload: &Value) -> Vec<(&'static str, String)> {
    let mut labels = Vec::new();
    if let Some(session) = payload_session_id(payload) {
        labels.push(("tempest.session", session.to_owned()));
    }
    if let Some(transcript) = ["transcript_path", "transcriptPath"]
        .iter()
        .find_map(|key| payload.get(*key)?.as_str().filter(|s| !s.is_empty()))
    {
        labels.push(("tempest.transcript", transcript.to_owned()));
    }
    labels
}

/// Events on which the details are worth sending. Tool calls are frequent
/// and carry nothing new.
pub fn carries_details(event_type: &str) -> bool {
    matches!(event_type, "session_start" | "pi_session_start" | "user_prompt" | "stop")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn events_map_to_statuses() {
        let state = |event| report_for(event).map(|report| (report.state, report.kind));
        assert_eq!(state("user_prompt"), Some(("working", None)));
        assert_eq!(state("pre_tool_use"), Some(("working", None)));
        assert_eq!(state("post_tool_use"), Some(("working", None)));
        assert_eq!(state("model_request"), Some(("working", None)));
        // Pi reports only its session file, not what it is doing.
        assert_eq!(state("pi_session_start"), None);
        assert!(carries_details("pi_session_start"));
        assert_eq!(state("permission_request"), Some(("blocked", Some("permission"))));
        assert_eq!(state("permission_prompt"), Some(("blocked", Some("permission"))));
        assert_eq!(state("stop"), Some(("done", None)));
        assert_eq!(state("session_start"), Some(("idle", None)));
        assert_eq!(state("idle_prompt"), Some(("idle", None)));
        assert_eq!(state("session_end"), Some(("clear", None)));
        assert_eq!(state("something_new"), None);
    }

    #[test]
    fn base64_matches_the_standard() {
        for (plain, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("user_prompt", "dXNlcl9wcm9tcHQ="),
        ] {
            assert_eq!(base64(plain.as_bytes()), encoded);
        }
    }

    #[test]
    fn sequences() {
        let working = report_for("user_prompt").unwrap();
        assert_eq!(
            osc_7501(&working, "claude", "user_prompt"),
            "\x1b]7501;state=working:app=claude:msg=dXNlcl9wcm9tcHQ=\x1b\\"
        );
        let blocked = report_for("permission_request").unwrap();
        assert!(
            osc_7501(&blocked, "codex", "permission_request")
                .starts_with("\x1b]7501;state=blocked:kind=permission:app=codex:msg=")
        );
        let clear = report_for("session_end").unwrap();
        assert_eq!(osc_7501(&clear, "claude", "session_end"), "\x1b]7501;state=clear\x1b\\");
    }

    #[test]
    fn details_come_from_whichever_spelling_the_agent_uses() {
        let claude = json!({ "session_id": "abc", "transcript_path": "/t.jsonl", "cwd": "/ws" });
        assert_eq!(
            labels_for(&claude),
            [("tempest.session", "abc".to_owned()), ("tempest.transcript", "/t.jsonl".to_owned())]
        );
        assert_eq!(
            labels_for(&json!({ "conversationId": "c1" })),
            [("tempest.session", "c1".to_owned())]
        );
        assert!(labels_for(&json!({ "session_id": "" })).is_empty());
        assert!(carries_details("stop") && !carries_details("pre_tool_use"));
    }

    #[test]
    fn antigravity_stop_respects_fully_idle() {
        let eval = |agent, payload: Value| {
            report_for_event("stop", agent, &payload)
                .map(|(report, msg)| (report.state, report.kind, msg))
        };

        // Fully idle -> turn is done.
        assert_eq!(
            eval(
                "antigravity",
                json!({
                    "hookEventName": "Stop",
                    "terminationReason": "NO_TOOL_CALL",
                    "fullyIdle": true,
                    "conversationId": "main-1"
                })
            ),
            Some(("done", None, "stop"))
        );

        // Explicitly not fully idle -> stay working.
        assert_eq!(
            eval(
                "antigravity",
                json!({
                    "hookEventName": "Stop",
                    "terminationReason": "NO_TOOL_CALL",
                    "fullyIdle": false,
                    "conversationId": "main-1"
                })
            ),
            Some(("working", None, "background_tasks"))
        );

        // Proto3 protojson omits `false` booleans: a populated Stop envelope
        // without `fullyIdle` means background tasks/subagents are still running.
        for payload in [
            json!({ "terminationReason": "NO_TOOL_CALL", "conversationId": "main-1" }),
            json!({ "hookEventName": "Stop", "conversationId": "main-1" }),
            json!({ "executionNum": 1, "conversationId": "main-1" }),
            json!({ "continuationActive": true, "conversationId": "main-1" }),
        ] {
            assert_eq!(
                eval("antigravity", payload.clone()),
                Some(("working", None, "background_tasks")),
                "{payload}"
            );
        }

        // Empty or unstructured payloads fall back to done.
        for payload in [Value::Null, json!({}), json!({ "conversationId": "main-1" })] {
            assert_eq!(
                eval("antigravity", payload.clone()),
                Some(("done", None, "stop")),
                "{payload}"
            );
        }

        // Other agents are unaffected by Antigravity's Stop fields.
        assert_eq!(
            eval("claude", json!({ "terminationReason": "NO_TOOL_CALL", "fullyIdle": false })),
            Some(("done", None, "stop"))
        );
    }

    #[test]
    fn antigravity_filters_subagent_and_foreign_conversations() {
        let working_main = SnapshotLookup::Known(TerminalSnapshot {
            session_id: Some("main-1".to_owned()),
            state: Some("working".to_owned()),
        });
        let done_main = SnapshotLookup::Known(TerminalSnapshot {
            session_id: Some("main-1".to_owned()),
            state: Some("done".to_owned()),
        });
        let idle_main = SnapshotLookup::Known(TerminalSnapshot {
            session_id: Some("main-1".to_owned()),
            state: Some("idle".to_owned()),
        });

        // Explicit subagent markers are always ignored for Antigravity.
        for payload in [
            json!({ "conversationId": "sub-1", "isSubagent": true }),
            json!({ "conversationId": "sub-1", "subagent": true }),
            json!({ "conversationId": "sub-1", "parentConversationId": "main-1" }),
        ] {
            assert!(is_foreign_antigravity_conversation(
                "antigravity",
                &payload,
                &SnapshotLookup::NotHosted
            ));
            assert!(is_foreign_antigravity_conversation("antigravity", &payload, &idle_main));
            assert!(!is_foreign_antigravity_conversation("claude", &payload, &working_main));
        }

        // While the main conversation is working, hooks from a different
        // conversationId are treated as child subagents/workers and ignored.
        let sub_payload = json!({ "conversationId": "sub-1", "fullyIdle": true });
        assert!(is_foreign_antigravity_conversation("antigravity", &sub_payload, &working_main));

        // An empty higher-priority alias (e.g. `session_id: ""`) must not hide
        // a populated `conversationId` (or `transcriptPath`).
        let aliased_sub = json!({
            "session_id": "",
            "conversationId": "sub-1",
            "transcript_path": "",
            "transcriptPath": "/tmp/sub-1.jsonl",
            "fullyIdle": true
        });
        assert_eq!(payload_session_id(&aliased_sub), Some("sub-1"));
        assert_eq!(
            labels_for(&aliased_sub),
            [
                ("tempest.session", "sub-1".to_owned()),
                ("tempest.transcript", "/tmp/sub-1.jsonl".to_owned()),
            ]
        );
        assert!(is_foreign_antigravity_conversation("antigravity", &aliased_sub, &working_main));

        // When hosted in herdr-core and the snapshot lookup fails/times out,
        // fail closed so a foreign Stop cannot reach /dev/tty.
        assert!(is_foreign_antigravity_conversation(
            "antigravity",
            &sub_payload,
            &SnapshotLookup::Unavailable
        ));
        assert!(!is_foreign_antigravity_conversation(
            "antigravity",
            &sub_payload,
            &SnapshotLookup::NotHosted
        ));

        // The main conversation itself is never ignored.
        let main_payload = json!({ "conversationId": "main-1", "fullyIdle": true });
        assert!(!is_foreign_antigravity_conversation("antigravity", &main_payload, &working_main));

        // Once idle or done, a new conversationId is accepted (e.g. `/new` or `/resume`).
        assert!(!is_foreign_antigravity_conversation("antigravity", &sub_payload, &done_main));
        assert!(!is_foreign_antigravity_conversation("antigravity", &sub_payload, &idle_main));

        // Before any session is recorded, accept the first conversation.
        let fresh = SnapshotLookup::Known(TerminalSnapshot {
            session_id: None,
            state: Some("working".to_owned()),
        });
        assert!(!is_foreign_antigravity_conversation("antigravity", &sub_payload, &fresh));
    }

    #[test]
    fn terminal_snapshot_from_rpc_prefers_newer_labelled_state() {
        let osc_only = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "labels": { "tempest.session": "main-1" },
                "status": { "state": "working" },
                "status_ms": 200
            }
        });
        assert_eq!(
            terminal_snapshot_from_rpc(&osc_only),
            Some(TerminalSnapshot {
                session_id: Some("main-1".to_owned()),
                state: Some("working".to_owned()),
            })
        );

        let newer_label = json!({
            "result": {
                "labels": {
                    "tempest.session": "main-1",
                    "tempest.status": "blocked:permission",
                    "tempest.status-at": "300"
                },
                "status": { "state": "working" },
                "status_ms": 200
            }
        });
        assert_eq!(
            terminal_snapshot_from_rpc(&newer_label),
            Some(TerminalSnapshot {
                session_id: Some("main-1".to_owned()),
                state: Some("blocked".to_owned()),
            })
        );

        let older_label = json!({
            "result": {
                "labels": {
                    "tempest.session": "main-1",
                    "tempest.status": "done",
                    "tempest.status-at": "100"
                },
                "status": { "state": "working" },
                "status_ms": 200
            }
        });
        assert_eq!(
            terminal_snapshot_from_rpc(&older_label),
            Some(TerminalSnapshot {
                session_id: Some("main-1".to_owned()),
                state: Some("working".to_owned()),
            })
        );

        // Non-object or null `result` must return None so callers treat the
        // lookup as Unavailable rather than Known(empty).
        assert_eq!(
            terminal_snapshot_from_rpc(&json!({ "jsonrpc": "2.0", "id": 1, "result": null })),
            None
        );
        assert_eq!(
            terminal_snapshot_from_rpc(&json!({ "jsonrpc": "2.0", "id": 1, "result": "bad" })),
            None
        );
    }

    #[test]
    fn vibe_notifications_and_subagents() {
        let eval = |event, payload: Value| {
            report_for_event(event, "vibe", &payload)
                .map(|(report, msg)| (report.state, report.kind, msg))
        };
        assert_eq!(
            eval("notification", json!({ "notification_type": "approval_requested" })),
            Some(("blocked", Some("permission"), "permission_prompt"))
        );
        assert_eq!(
            eval("notification", json!({ "notification_type": "question_asked" })),
            Some(("blocked", Some("permission"), "question_asked"))
        );
        assert_eq!(
            eval("notification", json!({ "notification_type": "turn_failed" })),
            Some(("done", None, "turn_failed"))
        );
        assert_eq!(eval("notification", json!({ "notification_type": "turn_completed" })), None);
        assert_eq!(eval("notification", json!({})), None);

        let working_main = SnapshotLookup::Known(TerminalSnapshot {
            session_id: Some("main-1".to_owned()),
            state: Some("working".to_owned()),
        });
        let blocked_main = SnapshotLookup::Known(TerminalSnapshot {
            session_id: Some("main-1".to_owned()),
            state: Some("blocked".to_owned()),
        });
        let done_main = SnapshotLookup::Known(TerminalSnapshot {
            session_id: Some("main-1".to_owned()),
            state: Some("done".to_owned()),
        });
        let working_fork = SnapshotLookup::Known(TerminalSnapshot {
            session_id: Some("fork-1".to_owned()),
            state: Some("working".to_owned()),
        });
        let idle_main = SnapshotLookup::Known(TerminalSnapshot {
            session_id: Some("main-1".to_owned()),
            state: Some("idle".to_owned()),
        });

        // Subagent running while main session is working, blocked, or done -> ignored.
        assert!(is_vibe_subagent(
            "stop",
            "vibe",
            &json!({ "session_id": "sub-1", "parent_session_id": "main-1" }),
            &working_main,
        ));
        assert!(is_vibe_subagent(
            "pre_tool_use",
            "vibe",
            &json!({ "session_id": "sub-1", "parent_session_id": "main-1" }),
            &blocked_main,
        ));
        assert!(is_vibe_subagent(
            "stop",
            "vibe",
            &json!({ "session_id": "sub-1", "parent_session_id": "main-1" }),
            &blocked_main,
        ));
        assert!(is_vibe_subagent(
            "stop",
            "vibe",
            &json!({ "session_id": "sub-1", "parent_session_id": "main-1" }),
            &done_main,
        ));
        assert!(is_vibe_subagent(
            "user_prompt",
            "vibe",
            &json!({ "session_id": "sub-1", "parent_session_id": "main-1" }),
            &done_main,
        ));
        // Fail closed when hosted snapshot lookup fails or terminal is not hosted.
        assert!(is_vibe_subagent(
            "stop",
            "vibe",
            &json!({ "session_id": "sub-1", "parent_session_id": "main-1" }),
            &SnapshotLookup::Unavailable,
        ));
        assert!(is_vibe_subagent(
            "stop",
            "vibe",
            &json!({ "session_id": "sub-1", "parent_session_id": "main-1" }),
            &SnapshotLookup::NotHosted,
        ));
        // Fork start carries parent_session_id + source="fork" -> accepted even without daemon.
        assert!(!is_vibe_subagent(
            "session_start",
            "vibe",
            &json!({ "session_id": "fork-1", "parent_session_id": "main-1", "source": "fork" }),
            &working_main,
        ));
        assert!(!is_vibe_subagent(
            "session_start",
            "vibe",
            &json!({ "session_id": "fork-1", "parent_session_id": "main-1", "source": "fork" }),
            &SnapshotLookup::NotHosted,
        ));
        // Subsequent events from the active forked session match snapshot.session_id -> accepted.
        assert!(!is_vibe_subagent(
            "stop",
            "vibe",
            &json!({ "session_id": "fork-1", "parent_session_id": "main-1" }),
            &working_fork,
        ));
        // Resuming a forked session when terminal is idle/done -> accepted; while blocked -> ignored.
        assert!(!is_vibe_subagent(
            "session_start",
            "vibe",
            &json!({ "session_id": "fork-1", "parent_session_id": "main-1", "source": "resume" }),
            &idle_main,
        ));
        assert!(!is_vibe_subagent(
            "session_start",
            "vibe",
            &json!({ "session_id": "fork-1", "parent_session_id": "main-1", "source": "resume" }),
            &done_main,
        ));
        assert!(is_vibe_subagent(
            "session_start",
            "vibe",
            &json!({ "session_id": "fork-1", "parent_session_id": "main-1", "source": "resume" }),
            &blocked_main,
        ));
        // Root session with null or missing parent -> accepted.
        assert!(!is_vibe_subagent(
            "stop",
            "vibe",
            &json!({ "session_id": "main-1", "parent_session_id": null }),
            &working_main,
        ));
        assert!(!is_vibe_subagent(
            "stop",
            "vibe",
            &json!({ "session_id": "main-1" }),
            &working_main,
        ));
        assert!(!is_vibe_subagent(
            "stop",
            "claude",
            &json!({ "session_id": "sub-1", "parent_session_id": "main-1" }),
            &working_main,
        ));
    }
}
