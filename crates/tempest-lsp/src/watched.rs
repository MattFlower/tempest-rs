//! Files a server asked to hear about (`workspace/didChangeWatchedFiles`).
//!
//! Tempest does not watch the workspace for its servers: it says it cannot
//! register watchers on request (`dynamicRegistration: false`), so servers
//! keep watching for themselves. It does tell them of the files it writes
//! itself, such as those a rename changes on disk. A server that registers
//! watchers all the same hears only of the files they cover.

use globset::{Glob, GlobBuilder, GlobMatcher};
use serde_json::{Value, json};

/// What happened to a file, as the protocol numbers it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileChange {
    Created = 1,
    Changed = 2,
    Deleted = 3,
}

impl FileChange {
    /// The bit of a watcher's `kind` that asks for this change.
    fn bit(self) -> u64 {
        match self {
            FileChange::Created => 1,
            FileChange::Changed => 2,
            FileChange::Deleted => 4,
        }
    }
}

struct Watcher {
    /// The folder a relative pattern is under; `None` for a pattern
    /// matched against the whole path.
    base: Option<String>,
    glob: GlobMatcher,
    /// Which changes it wants: created 1, changed 2, deleted 4.
    kind: u64,
}

impl Watcher {
    fn parse(watcher: &Value) -> Option<Watcher> {
        let kind = watcher["kind"].as_u64().unwrap_or(7);
        let (base, pattern) = match &watcher["globPattern"] {
            Value::String(pattern) => (None, pattern.as_str()),
            relative => {
                let base = match &relative["baseUri"] {
                    Value::String(uri) => uri.as_str(),
                    folder => folder["uri"].as_str()?,
                };
                let base = crate::uri_path(base)?;
                (Some(base.trim_end_matches('/').to_owned()), relative["pattern"].as_str()?)
            }
        };
        // `*` stays within one part of the path, as the protocol says;
        // `{a,b}` and `[..]` are understood.
        let glob = GlobBuilder::new(pattern)
            .literal_separator(true)
            .build()
            .or_else(|_| Glob::new(pattern))
            .ok()?
            .compile_matcher();
        Some(Watcher { base, glob, kind })
    }

    fn covers(&self, path: &str, change: FileChange) -> bool {
        if self.kind & change.bit() == 0 {
            return false;
        }
        match &self.base {
            None => self.glob.is_match(path) || self.glob.is_match(path.trim_start_matches('/')),
            Some(base) => path
                .strip_prefix(base.as_str())
                .and_then(|rest| rest.strip_prefix('/'))
                .is_some_and(|rest| self.glob.is_match(rest)),
        }
    }
}

/// The watchers a server has registered, by registration id.
#[derive(Default)]
pub struct Watchers {
    registrations: Vec<(String, Vec<Watcher>)>,
}

impl Watchers {
    /// Take in a `client/registerCapability` request's params.
    pub fn register(&mut self, params: &Value) {
        for registration in params["registrations"].as_array().into_iter().flatten() {
            if registration["method"] != "workspace/didChangeWatchedFiles" {
                continue;
            }
            let id = registration["id"].as_str().unwrap_or_default().to_owned();
            let watchers = registration["registerOptions"]["watchers"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Watcher::parse)
                .collect();
            self.registrations.retain(|(known, _)| *known != id);
            self.registrations.push((id, watchers));
        }
    }

    /// Take in a `client/unregisterCapability` request's params. The
    /// protocol spells their list `unregisterations`.
    pub fn unregister(&mut self, params: &Value) {
        let list = params.get("unregisterations").or_else(|| params.get("unregistrations"));
        for gone in list.and_then(Value::as_array).into_iter().flatten() {
            if gone["method"] == "workspace/didChangeWatchedFiles" {
                let id = gone["id"].as_str().unwrap_or_default();
                self.registrations.retain(|(known, _)| known != id);
            }
        }
    }

    /// Whether the server has registered any watchers at all.
    pub fn any(&self) -> bool {
        !self.registrations.is_empty()
    }

    /// Whether a registered watcher covers this change of `path`.
    pub fn covers(&self, path: &str, change: FileChange) -> bool {
        self.registrations.iter().flat_map(|(_, list)| list).any(|w| w.covers(path, change))
    }
}

/// The params of a `workspace/didChangeWatchedFiles` notification.
pub fn notification(changes: &[(String, FileChange)]) -> Value {
    let changes: Vec<Value> = changes
        .iter()
        .map(|(path, change)| json!({ "uri": crate::file_uri(path), "type": *change as u8 }))
        .collect();
    json!({ "changes": changes })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registered(watchers: Value) -> Watchers {
        let mut all = Watchers::default();
        all.register(&json!({ "registrations": [{
            "id": "w1", "method": "workspace/didChangeWatchedFiles",
            "registerOptions": { "watchers": watchers },
        }]}));
        all
    }

    #[test]
    fn a_pattern_covers_the_paths_and_changes_it_names() {
        let all = registered(json!([{ "globPattern": "**/*.{rs,toml}" }]));
        assert!(all.any());
        assert!(all.covers("/ws/app/src/main.rs", FileChange::Changed));
        assert!(all.covers("/ws/app/Cargo.toml", FileChange::Created));
        assert!(!all.covers("/ws/app/README.md", FileChange::Changed));

        let only_created = registered(json!([{ "globPattern": "**/*.go", "kind": 1 }]));
        assert!(only_created.covers("/ws/a.go", FileChange::Created));
        assert!(!only_created.covers("/ws/a.go", FileChange::Changed));
    }

    #[test]
    fn a_relative_pattern_is_under_its_folder_and_a_star_stays_in_one_part() {
        let all = registered(json!([{
            "globPattern": { "baseUri": "file:///ws/app", "pattern": "src/*.ts" },
        }]));
        assert!(all.covers("/ws/app/src/a.ts", FileChange::Changed));
        assert!(!all.covers("/ws/app/src/deep/a.ts", FileChange::Changed));
        assert!(!all.covers("/ws/other/src/a.ts", FileChange::Changed));

        let folder = registered(json!([{
            "globPattern": { "baseUri": { "uri": "file:///ws/app/", "name": "app" }, "pattern": "**/*.ts" },
        }]));
        assert!(folder.covers("/ws/app/src/deep/a.ts", FileChange::Changed));
    }

    #[test]
    fn registrations_are_replaced_and_taken_back_by_id() {
        let mut all = registered(json!([{ "globPattern": "**/*.rs" }]));
        // Another method's registration is not about files.
        all.register(
            &json!({ "registrations": [{ "id": "f", "method": "textDocument/formatting" }]}),
        );
        all.unregister(
            &json!({ "unregisterations": [{ "id": "f", "method": "textDocument/formatting" }]}),
        );
        assert!(all.covers("/a.rs", FileChange::Changed));
        all.unregister(&json!({ "unregisterations": [{ "id": "w1", "method": "workspace/didChangeWatchedFiles" }]}));
        assert!(!all.any());
        assert!(!all.covers("/a.rs", FileChange::Changed));
    }

    #[test]
    fn the_notification_names_files_by_uri_and_change_by_number() {
        let params = notification(&[("/ws/a b.rs".into(), FileChange::Changed)]);
        assert_eq!(params, json!({ "changes": [{ "uri": "file:///ws/a%20b.rs", "type": 2 }] }));
    }
}
