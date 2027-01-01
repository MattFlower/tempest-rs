//! The checked-in contract: the schema matches the code, it only grows
//! from the baseline, and every recorded fixture decodes.
//!
//! `UPDATE_SCHEMA=1 cargo test -p tempest-companion --test schema` rewrites
//! `schema/v1.json` after a deliberate change. The baseline
//! (`schema/v1.baseline.json`) is the schema of the last released Tempest
//! and is replaced only when a release ships.

use std::path::{Path, PathBuf};

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tempest_companion::api::{
    AgentHistory, AgentList, AgentScreen, ChallengeReply, CreateWorktreeRequest, ErrorReply, Event,
    Hello, InputReply, InterruptRequest, KeyRequest, LaunchOptions, LaunchRequest, Notice,
    NotificationKey, NotificationLog, Notifications, NotificationsRequest, PairReply, PairRequest,
    PairingCode, SeenReply, SeenRequest, SendRequest, SessionReply, SessionRequest, StartReply,
    StreamMessage, TerminalList, WorktreeList,
};
use tempest_companion::notify::seal;
use tempest_companion::schema;
use tempest_core::companion::store::{
    auth_message, base64_decode, check_digits, pair_message, phone_id,
};

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("schema")
}

#[test]
fn the_checked_in_schema_is_the_one_the_code_makes() {
    let path = dir().join("v1.json");
    let made = schema::v1_text();
    if std::env::var_os("UPDATE_SCHEMA").is_some() {
        std::fs::write(&path, &made).unwrap();
        return;
    }
    let checked_in = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        checked_in == made,
        "schema/v1.json is out of date; run UPDATE_SCHEMA=1 cargo test -p tempest-companion --test schema"
    );
}

#[test]
fn the_schema_only_grows_from_the_last_release() {
    let base: Value =
        serde_json::from_str(&std::fs::read_to_string(dir().join("v1.baseline.json")).unwrap())
            .unwrap();
    let violations = schema::growth_violations(&base, &schema::v1());
    assert!(
        violations.is_empty(),
        "the v1 API may only grow (docs/companion-api.md); a breaking change needs /v2:\n{}",
        violations.join("\n")
    );
}

/// Decodes into `T` and encodes back to the same JSON: nothing in the
/// fixture is unknown to the type, and nothing is lost.
fn round_trip<T: DeserializeOwned + Serialize>(name: &str, fixture: &Value) {
    let decoded: T = serde_json::from_value(fixture.clone())
        .unwrap_or_else(|error| panic!("{name} does not decode: {error}"));
    assert_eq!(&serde_json::to_value(decoded).unwrap(), fixture, "{name} changes on a round trip");
}

#[test]
fn every_fixture_decodes() {
    let mut names: Vec<String> = std::fs::read_dir(dir().join("fixtures"))
        .unwrap()
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.ends_with(".json"))
        .collect();
    names.sort();
    assert!(names.len() >= 40, "fixtures are missing: {names:?}");
    for name in names {
        let text = std::fs::read_to_string(dir().join("fixtures").join(&name)).unwrap();
        let fixture: Value = serde_json::from_str(&text).unwrap();
        match name.as_str() {
            "hello.json" => round_trip::<Hello>(&name, &fixture),
            "worktrees.json" => round_trip::<WorktreeList>(&name, &fixture),
            "agents.json" => round_trip::<AgentList>(&name, &fixture),
            "terminals.json" => round_trip::<TerminalList>(&name, &fixture),
            "pairing-code.json" => round_trip::<PairingCode>(&name, &fixture),
            "pair-request.json" => round_trip::<PairRequest>(&name, &fixture),
            "pair-reply.json" => round_trip::<PairReply>(&name, &fixture),
            "auth-challenge.json" => round_trip::<ChallengeReply>(&name, &fixture),
            "auth-session-request.json" => round_trip::<SessionRequest>(&name, &fixture),
            "auth-session.json" => round_trip::<SessionReply>(&name, &fixture),
            "agent-screen.json"
            | "agent-screen-prompt.json"
            | "agent-screen-unchanged.json"
            | "agent-screen-colors.json" => round_trip::<AgentScreen>(&name, &fixture),
            "agent-history.json" => round_trip::<AgentHistory>(&name, &fixture),
            "send-request.json" => round_trip::<SendRequest>(&name, &fixture),
            "keys-request.json" => round_trip::<KeyRequest>(&name, &fixture),
            "interrupt-request.json" => round_trip::<InterruptRequest>(&name, &fixture),
            "input-reply.json" | "input-reply-repeated.json" | "input-reply-interrupt.json" => {
                round_trip::<InputReply>(&name, &fixture)
            }
            "seen-request.json" => round_trip::<SeenRequest>(&name, &fixture),
            "seen-reply.json" => round_trip::<SeenReply>(&name, &fixture),
            "launch-options.json" => round_trip::<LaunchOptions>(&name, &fixture),
            "launch-request.json" => round_trip::<LaunchRequest>(&name, &fixture),
            "create-worktree-request.json" => round_trip::<CreateWorktreeRequest>(&name, &fixture),
            "notifications.json" | "notifications-unavailable.json" => {
                round_trip::<Notifications>(&name, &fixture)
            }
            "notifications-request.json" => round_trip::<NotificationsRequest>(&name, &fixture),
            "notification-key.json" => round_trip::<NotificationKey>(&name, &fixture),
            "notification-log.json" => round_trip::<NotificationLog>(&name, &fixture),
            "notice.json" => round_trip::<Notice>(&name, &fixture),
            "vector-notice.json" => notice_vector_holds(&fixture),
            "vector-pair.json" | "vector-auth.json" => vector_holds(&name, &fixture),
            name if name.starts_with("start-reply-") => round_trip::<StartReply>(name, &fixture),
            name if name.starts_with("stream-") => round_trip::<StreamMessage>(name, &fixture),
            name if name.starts_with("event-") => round_trip::<Event>(name, &fixture),
            name if name.starts_with("error-") => round_trip::<ErrorReply>(name, &fixture),
            other => panic!("no type for fixture {other}"),
        }
    }
}

/// A signing vector says what a phone signs and shows a signature the
/// daemon accepts. Everything in it must follow from its inputs, by the
/// same functions the daemon uses.
fn vector_holds(name: &str, vector: &Value) {
    let text = |field: &str| vector[field].as_str().unwrap_or_else(|| panic!("{name}: {field}"));
    let key = base64_decode(text("publicKey")).unwrap();
    assert_eq!((key.len(), key[0]), (65, 4), "{name}: an uncompressed P-256 point");
    assert_eq!(phone_id(&key), text("phoneId"), "{name}");
    let message = if name.starts_with("vector-pair") {
        assert_eq!(check_digits(text("publicKey")), text("checkDigits"), "{name}");
        pair_message(text("fingerprint"), text("code"), text("publicKey"))
    } else {
        auth_message(text("fingerprint"), text("phoneId"), text("challenge"))
    };
    assert_eq!(message, text("message"), "{name}");
    let signature = base64_decode(text("signature")).unwrap();
    ring::signature::UnparsedPublicKey::new(&ring::signature::ECDSA_P256_SHA256_ASN1, &key)
        .verify(message.as_bytes(), &signature)
        .unwrap_or_else(|_| panic!("{name}: the signature does not verify"));
}

/// The vector a phone's extension is tested with. It was made by another
/// implementation, so that two agree on it.
fn notice_vector_holds(vector: &Value) {
    let text = |field: &str| vector[field].as_str().unwrap_or_else(|| panic!("{field}"));
    let bytes = |field: &str| base64_decode(text(field)).unwrap();
    let key = bytes("key").try_into().unwrap();
    assert_eq!(seal::key_id(&key), text("keyId"));
    assert_eq!(seal::additional_data(text("keyId"), text("record")), text("additionalData"));
    let notice: Notice = serde_json::from_value(vector["notice"].clone()).unwrap();
    assert_eq!(seal::open(text("sealed"), text("record"), &key), Some(notice.clone()));
    let sealed = seal::seal_with(&notice, &key, bytes("nonce").try_into().unwrap());
    assert_eq!(sealed, text("sealed"));
}

#[test]
fn the_qr_code_the_app_makes_is_the_one_in_the_schema() {
    let made = tempest_core::companion::store::pairing_code(
        "Studio Mac",
        &["192.168.1.20".to_owned()],
        7419,
        &"ab".repeat(32),
        &"cd".repeat(16),
    );
    let decoded: PairingCode = serde_json::from_value(made.clone()).unwrap();
    assert_eq!(decoded.tempest, 1);
    assert_eq!(serde_json::to_value(decoded).unwrap(), made);
}
