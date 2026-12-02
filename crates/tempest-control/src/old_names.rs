//! The names worktrees had before they were called that. tempest2, older
//! builds and scripts written against them read `workspace`, `workspaces`,
//! `workspacePath`, ..., so whatever Tempest writes out carries each
//! `worktree` key under its old name as well.

use serde_json::{Map, Value};

/// The keys Tempest renamed, and their old names. Only these: a key made
/// from data, such as a name or a path, is never one.
const RENAMED: &[(&str, &str)] = &[
    ("worktree", "workspace"),
    ("worktrees", "workspaces"),
    ("worktreePath", "workspacePath"),
    ("worktreeId", "workspaceId"),
    ("worktreeName", "workspaceName"),
    ("fromWorktreeName", "fromWorkspaceName"),
    ("callerWorktree", "callerWorkspace"),
];

/// A key's old name, if it has one: `worktreePath` is `workspacePath`.
fn old_key(key: &str) -> Option<&'static str> {
    RENAMED.iter().find(|(new, _)| *new == key).map(|(_, old)| *old)
}

/// `value` with every renamed key also under its old name, unless that
/// name is already taken.
pub fn add(value: Value) -> Value {
    match value {
        Value::Object(object) => {
            let copies: Vec<(&str, Value)> = object
                .iter()
                .filter_map(|(key, value)| Some((old_key(key)?, value)))
                .filter(|(old, _)| !object.contains_key(*old))
                .map(|(old, value)| (old, add(value.clone())))
                .collect();
            let mut out: Map<String, Value> =
                object.into_iter().map(|(key, value)| (key, add(value))).collect();
            out.extend(copies.into_iter().map(|(old, value)| (old.to_owned(), value)));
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
            let olds: Vec<&str> = object.keys().filter_map(|key| old_key(key)).collect();
            Value::Object(
                object
                    .into_iter()
                    .filter(|(key, _)| !olds.contains(&key.as_str()))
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
        // A name that is taken is not overwritten, and a key made from data is
        // not copied.
        let taken = add(json!({ "worktree": "new", "workspace": "own", "worktree1": 1 }));
        assert_eq!(taken, json!({ "worktree": "new", "workspace": "own", "worktree1": 1 }));
    }
}
