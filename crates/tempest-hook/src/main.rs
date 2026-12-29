//! `tempest-hook <event_type> [agent]`
//!
//! Run by coding agents from their hook configuration, with the hook's
//! JSON on stdin. Reports the agent's status to herdr-core by writing OSC
//! 7501 to the terminal, and attaches the session id and transcript path
//! to the terminal as labels.
//!
//! It must never hold up or fail the agent: every step is bounded, errors
//! are swallowed, and the exit status is always 0.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use serde_json::{Value, json};
use tempest_hook::{
    SnapshotLookup, carries_details, is_foreign_antigravity_conversation, is_vibe_subagent,
    labels_for, osc_7501, payload_has_vibe_parent, payload_is_explicit_subagent,
    payload_session_id, report_for_event, terminal_snapshot_from_rpc,
};

const IO_TIMEOUT: Duration = Duration::from_millis(500);

/// One JSON-RPC call to herdr-core in plain mode: a line out, a line back.
fn core_call(socket: &str, method: &str, params: Value) -> Option<Value> {
    let mut stream = UnixStream::connect(socket).ok()?;
    stream.set_read_timeout(Some(IO_TIMEOUT)).ok()?;
    stream.set_write_timeout(Some(IO_TIMEOUT)).ok()?;
    let request = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    stream.write_all(format!("{request}\n").as_bytes()).ok()?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).ok()?;
    serde_json::from_str(&line).ok()
}

fn terminal_snapshot() -> SnapshotLookup {
    let (Ok(socket), Ok(terminal)) =
        (std::env::var("HC_TERMINAL_SOCKET"), std::env::var("HC_TERMINAL_ID"))
    else {
        return SnapshotLookup::NotHosted;
    };
    let Some(response) = core_call(&socket, "terminal.get", json!({ "terminal": terminal })) else {
        return SnapshotLookup::Unavailable;
    };
    match terminal_snapshot_from_rpc(&response) {
        Some(snapshot) => SnapshotLookup::Known(snapshot),
        None => SnapshotLookup::Unavailable,
    }
}

fn set_labels(labels: Vec<(&'static str, String)>) {
    let (Ok(socket), Ok(terminal)) =
        (std::env::var("HC_TERMINAL_SOCKET"), std::env::var("HC_TERMINAL_ID"))
    else {
        return;
    };
    if labels.is_empty() {
        return;
    }
    let labels: serde_json::Map<String, Value> =
        labels.into_iter().map(|(key, value)| (key.to_owned(), Value::from(value))).collect();
    core_call(&socket, "terminal.label", json!({ "terminal": terminal, "labels": labels }));
}

fn run() -> Option<()> {
    let mut args = std::env::args().skip(1);
    let event_type = args.next()?;
    if matches!(event_type.as_str(), "--version" | "-V") {
        let _ = std::io::stdout()
            .write_all(format!("tempest-hook {}\n", env!("CARGO_PKG_VERSION")).as_bytes());
        let _ = std::io::stdout().flush();
        return Some(());
    }
    let agent = args.next().unwrap_or_else(|| "claude".to_owned());

    // Antigravity expects every hook to print a JSON object: no decision,
    // no injected steps. Say so before doing anything else.
    if agent == "antigravity" {
        let _ = std::io::stdout().write_all(b"{}\n");
        let _ = std::io::stdout().flush();
    }

    // Read up to 4 MiB so large Vibe stop payloads still parse cleanly rather
    // than truncating mid-JSON and dropping `parent_session_id`.
    const MAX_HOOK_STDIN: u64 = 4 * 1024 * 1024;
    let mut input = String::new();
    let _ = std::io::stdin().take(MAX_HOOK_STDIN).read_to_string(&mut input);
    let parsed = serde_json::from_str::<Value>(&input);
    let payload: Value = match parsed {
        Ok(value) => value,
        // For Vibe, fail closed if a non-empty payload was truncated or
        // unparseable so an oversized child subagent hook cannot slip past
        // `parent_session_id` filtering and mark the parent terminal done.
        Err(_) if agent == "vibe" && !input.trim().is_empty() => return Some(()),
        Err(_) => Value::Null,
    };

    if agent == "vibe" {
        let needs_lookup = !payload_is_explicit_subagent(&payload)
            && payload_has_vibe_parent(&payload)
            && !(event_type == "session_start"
                && payload.get("source").and_then(Value::as_str) == Some("fork"));
        let lookup = if needs_lookup { terminal_snapshot() } else { SnapshotLookup::NotHosted };
        if is_vibe_subagent(&event_type, &agent, &payload, &lookup) {
            return Some(());
        }
    }

    if agent == "antigravity" {
        let lookup =
            if !payload_is_explicit_subagent(&payload) && payload_session_id(&payload).is_some() {
                terminal_snapshot()
            } else {
                SnapshotLookup::NotHosted
            };
        if is_foreign_antigravity_conversation(&agent, &payload, &lookup) {
            return Some(());
        }
    }

    let mut pending_labels = Vec::new();
    if let Some((report, msg_event)) = report_for_event(&event_type, &agent, &payload) {
        let sequence = osc_7501(&report, &agent, msg_event);
        let written = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/tty")
            .and_then(|mut tty| tty.write_all(sequence.as_bytes()));
        if written.is_err() {
            // No terminal to write to, as under some sandboxes. Leave the
            // status where the app can still find it.
            let status = match report.kind {
                Some(kind) => format!("{}:{kind}", report.state),
                None => report.state.to_owned(),
            };
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |since| since.as_millis());
            pending_labels.extend([
                ("tempest.status", status),
                ("tempest.status-at", now.to_string()),
                ("tempest.status-event", msg_event.to_owned()),
            ]);
        }
    }
    if carries_details(&event_type) {
        pending_labels.extend(labels_for(&payload));
    }
    set_labels(pending_labels);
    Some(())
}

fn main() {
    let _ = run();
    // Whatever happened, the agent must carry on.
    std::process::exit(0);
}
