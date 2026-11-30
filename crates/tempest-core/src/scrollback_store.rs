//! Saved terminal contents, one file per terminal under `scrollback/`, so
//! that a restored tab can show what was on screen before. Kept apart from
//! `session-state.json` so that saving scrollback never rewrites the layout
//! file, and one bad file cannot affect anything else.

use std::collections::{HashMap, HashSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::config::Paths;

/// What is saved for one terminal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScrollbackRecord {
    /// Terminal output, including escape sequences, to replay.
    pub scrollback: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StoredRecord<'a> {
    scrollback: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd: Option<&'a str>,
    updated_at: String,
}

/// Terminal ids are UUIDs. Anything else is refused, since the id becomes a file name.
pub fn is_terminal_id(id: &str) -> bool {
    let groups = [8, 4, 4, 4, 12];
    let mut parts = id.split('-');
    groups.iter().all(|&length| {
        parts
            .next()
            .is_some_and(|part| part.len() == length && part.bytes().all(|b| b.is_ascii_hexdigit()))
    }) && parts.next().is_none()
}

#[derive(Clone, Debug)]
pub struct ScrollbackStore {
    dir: PathBuf,
}

impl ScrollbackStore {
    pub fn new(paths: &Paths) -> Self {
        Self {
            dir: paths.scrollback_dir(),
        }
    }

    fn file_for(&self, id: &str) -> std::io::Result<PathBuf> {
        if !is_terminal_id(id) {
            return Err(std::io::Error::other(format!(
                "ScrollbackStore: invalid terminalId {id:?}"
            )));
        }
        Ok(self.dir.join(format!("{id}.json")))
    }

    fn set_mode(path: &Path, mode: u32) {
        // Best effort: some filesystems do not support permissions.
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
    }

    /// Save a terminal's contents. The directory and file are private to the user.
    pub fn write(&self, id: &str, record: &ScrollbackRecord) -> std::io::Result<()> {
        let file = self.file_for(id)?;
        std::fs::create_dir_all(&self.dir)?;
        Self::set_mode(&self.dir, 0o700);

        let stored = StoredRecord {
            scrollback: &record.scrollback,
            cwd: record.cwd.as_deref(),
            updated_at: humantime::format_rfc3339_millis(SystemTime::now()).to_string(),
        };
        let temporary = self
            .dir
            .join(format!("{id}.json.tmp-{}", std::process::id()));
        let written = std::fs::write(
            &temporary,
            serde_json::to_vec(&stored).expect("record serializes"),
        )
        .map(|()| Self::set_mode(&temporary, 0o600))
        .and_then(|()| std::fs::rename(&temporary, &file));
        if written.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        written
    }

    /// A terminal's saved contents; `None` if there are none or they are unreadable.
    pub fn read(&self, id: &str) -> Option<ScrollbackRecord> {
        let bytes = std::fs::read(self.file_for(id).ok()?).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    pub fn read_many<'a>(
        &self,
        ids: impl IntoIterator<Item = &'a str>,
    ) -> HashMap<String, ScrollbackRecord> {
        ids.into_iter()
            .filter_map(|id| Some((id.to_owned(), self.read(id)?)))
            .collect()
    }

    pub fn delete(&self, id: &str) {
        if let Ok(file) = self.file_for(id) {
            let _ = std::fs::remove_file(file);
        }
    }

    /// Every terminal id with a file on disk.
    pub fn list_ids(&self) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut ids: Vec<String> = entries
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter_map(|name| name.strip_suffix(".json").map(str::to_owned))
            .filter(|id| is_terminal_id(id))
            .collect();
        ids.sort();
        ids
    }

    /// Delete the files of terminals not in `live_ids`, returning how many
    /// went. Only call this with the complete set: anything left out is lost.
    pub fn gc(&self, live_ids: &HashSet<String>) -> usize {
        self.list_ids()
            .into_iter()
            .filter(|id| !live_ids.contains(id))
            .filter(|id| std::fs::remove_file(self.dir.join(format!("{id}.json"))).is_ok())
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "11111111-2222-3333-4444-555555555555";
    const B: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

    fn store() -> (tempfile::TempDir, ScrollbackStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = ScrollbackStore::new(&Paths::new(dir.path()));
        (dir, store)
    }

    fn record(text: &str, cwd: Option<&str>) -> ScrollbackRecord {
        ScrollbackRecord {
            scrollback: text.into(),
            cwd: cwd.map(str::to_owned),
        }
    }

    #[test]
    fn terminal_ids_are_uuids() {
        assert!(is_terminal_id(A) && is_terminal_id(B));
        assert!(is_terminal_id("AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE"));
        for bad in [
            "",
            "../../etc/passwd",
            "11111111-2222-3333-4444-55555555555",
            "11111111222233334444555555555555",
            "1111111g-2222-3333-4444-555555555555",
            &format!("{A}-extra"),
        ] {
            assert!(!is_terminal_id(bad), "{bad}");
        }
    }

    #[test]
    fn round_trips_and_overwrites() {
        let (_dir, store) = store();
        assert_eq!(store.read(A), None);
        store
            .write(A, &record("\x1b[31mred\x1b[0m\r\nline two", Some("/tmp")))
            .unwrap();
        assert_eq!(
            store.read(A),
            Some(record("\x1b[31mred\x1b[0m\r\nline two", Some("/tmp")))
        );
        store.write(A, &record("newer", None)).unwrap();
        assert_eq!(store.read(A), Some(record("newer", None)));
        store.delete(A);
        store.delete(A);
        assert_eq!(store.read(A), None);
    }

    #[test]
    fn files_are_private_and_in_tempest2s_format() {
        let (dir, store) = store();
        store.write(A, &record("text", Some("/work"))).unwrap();
        let scrollback = dir.path().join("scrollback");
        let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&scrollback), 0o700);
        assert_eq!(mode(&scrollback.join(format!("{A}.json"))), 0o600);
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(scrollback.join(format!("{A}.json"))).unwrap())
                .unwrap();
        assert_eq!(raw["scrollback"], "text");
        assert_eq!(raw["cwd"], "/work");
        assert!(raw["updatedAt"].as_str().unwrap().ends_with('Z'));
        // No temporary file is left behind.
        assert_eq!(std::fs::read_dir(&scrollback).unwrap().count(), 1);
    }

    #[test]
    fn invalid_ids_and_corrupt_files_are_handled() {
        let (dir, store) = store();
        assert!(store.write("../escape", &record("x", None)).is_err());
        assert_eq!(store.read("../escape"), None);
        store.write(A, &record("ok", None)).unwrap();
        std::fs::write(
            dir.path().join("scrollback").join(format!("{B}.json")),
            "{ not json",
        )
        .unwrap();
        assert_eq!(store.read(B), None);
        let many = store.read_many([A, B, "nope"]);
        assert_eq!(many.len(), 1);
        assert_eq!(many[A].scrollback, "ok");
    }

    #[test]
    fn gc_keeps_only_live_terminals() {
        let (dir, store) = store();
        assert_eq!(store.gc(&HashSet::new()), 0);
        store.write(A, &record("a", None)).unwrap();
        store.write(B, &record("b", None)).unwrap();
        std::fs::write(dir.path().join("scrollback/notes.txt"), "unrelated").unwrap();
        assert_eq!(store.list_ids(), [A, B]);
        assert_eq!(store.gc(&HashSet::from([A.to_owned()])), 1);
        assert_eq!(store.list_ids(), [A]);
        assert!(dir.path().join("scrollback/notes.txt").exists());
    }
}
