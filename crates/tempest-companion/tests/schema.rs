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
use tempest_companion::api::{AgentList, ErrorReply, Event, Hello, WorktreeList};
use tempest_companion::schema;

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
    assert!(names.len() >= 10, "fixtures are missing: {names:?}");
    for name in names {
        let text = std::fs::read_to_string(dir().join("fixtures").join(&name)).unwrap();
        let fixture: Value = serde_json::from_str(&text).unwrap();
        match name.as_str() {
            "hello.json" => round_trip::<Hello>(&name, &fixture),
            "worktrees.json" => round_trip::<WorktreeList>(&name, &fixture),
            "agents.json" => round_trip::<AgentList>(&name, &fixture),
            name if name.starts_with("event-") => round_trip::<Event>(name, &fixture),
            name if name.starts_with("error-") => round_trip::<ErrorReply>(name, &fixture),
            other => panic!("no type for fixture {other}"),
        }
    }
}
