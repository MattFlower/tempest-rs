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
    let text = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| payload.get(key)?.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let mut labels = Vec::new();
    if let Some(session) = text(&["session_id", "sessionId", "conversationId"]) {
        labels.push(("tempest.session", session));
    }
    if let Some(transcript) = text(&["transcript_path", "transcriptPath"]) {
        labels.push(("tempest.transcript", transcript));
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
}
