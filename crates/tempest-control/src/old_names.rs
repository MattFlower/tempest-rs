//! The names worktrees had before they were called that. tempest2, older
//! builds and scripts written against them read `workspace`, `workspaces`,
//! `workspacePath`, ..., so whatever Tempest writes out carries each
//! `worktree` key under its old name as well.

use serde_json::{Map, Value};

/// A key's old name, if it has one: `worktreePath` is `workspacePath`.
/// Only names, never paths or other text that happens to be a key.
fn old_key(key: &str) -> Option<String> {
    let is_name = key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    let old = key.replace("worktree", "workspace").replace("Worktree", "Workspace");
    (is_name && old != key).then_some(old)
}

/// `value` with every `worktree` key also under its old name.
pub fn add(value: Value) -> Value {
    match value {
        Value::Object(object) => {
            let mut out = Map::new();
            for (key, value) in object {
                let value = add(value);
                if let Some(old) = old_key(&key) {
                    out.insert(old, value.clone());
                }
                out.insert(key, value);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(add).collect()),
        other => other,
    }
}

/// `value` without the old names [`add`] wrote beside the new ones, so it
/// reads as one key each. An old name alone is kept, for what an older
/// build wrote.
pub fn drop(value: Value) -> Value {
    match value {
        Value::Object(object) => {
            let olds: Vec<String> = object.keys().filter_map(|key| old_key(key)).collect();
            Value::Object(
                object
                    .into_iter()
                    .filter(|(key, _)| !olds.contains(key))
                    .map(|(key, value)| (key, drop(value)))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.into_iter().map(drop).collect()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn worktree_keys_are_written_under_both_names_and_read_as_one() {
        let new = json!({
            "worktrees": [{ "worktreePath": "/ws/a", "id": "w" }],
            "agent": { "worktree": "api", "fromWorktreeName": "x" },
            "/tempest/worktrees/a": 1,
            "path": "/tempest/worktrees/a",
        });
        let both = add(new.clone());
        assert_eq!(both["workspaces"][0]["workspacePath"], "/ws/a");
        assert_eq!(both["worktrees"][0]["worktreePath"], "/ws/a");
        assert_eq!(both["agent"]["workspace"], "api");
        assert_eq!(both["agent"]["fromWorkspaceName"], "x");
        assert!(both.get("/tempest/workspaces/a").is_none(), "a path is not a name");
        assert_eq!(both["path"], "/tempest/worktrees/a", "values are left alone");
        assert_eq!(drop(both), new);
        let old_only = json!({ "fromWorkspaceName": "x" });
        assert_eq!(drop(old_only.clone()), old_only);
    }
}
