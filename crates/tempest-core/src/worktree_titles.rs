//! What worktrees are called in the sidebar when their own names say too
//! little: a title a person or an agent gives one, kept by its path in
//! `worktree-titles.json`.
//!
//! The file is written by the app and by the `tempest` command line (an
//! agent's `set_worktree_title`), neither of which can reach the other, so
//! every change reads it afresh and writes it whole. A title a person chose
//! is not replaced by an agent's.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::config::{Paths, read_json, to_pretty_json, write_atomic};

/// The longest title kept, in characters.
pub const MAX_TITLE_CHARS: usize = 80;

/// Who gave a worktree its title.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TitleSource {
    User,
    Agent,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeTitle {
    pub title: String,
    pub by: TitleSource,
}

/// What came of asking for a title.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TitleOutcome {
    /// The worktree's title now (`None` when it has none), and whether
    /// that is different from before.
    Set { title: Option<String>, changed: bool },
    /// An agent asked, and the title a person chose stays.
    KeptUsers(String),
}

impl TitleOutcome {
    /// The title the worktree has now, whatever came of the request.
    pub fn title(&self) -> Option<&str> {
        match self {
            TitleOutcome::Set { title, .. } => title.as_deref(),
            TitleOutcome::KeptUsers(kept) => Some(kept),
        }
    }
}

/// A title as it is kept: one line, no control characters, runs of white
/// space as one space, and no longer than [`MAX_TITLE_CHARS`]. `None` when
/// nothing is left.
pub fn clean(title: &str) -> Option<String> {
    let words: Vec<&str> = title
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
        .collect();
    let joined = words.join(" ");
    let cut: String = joined.chars().take(MAX_TITLE_CHARS).collect();
    let cut = cut.trim_end().to_owned();
    (!cut.is_empty()).then_some(cut)
}

/// Every title, by worktree path. Entries that cannot be read are left out.
pub fn load(paths: &Paths) -> BTreeMap<String, WorktreeTitle> {
    let Some(serde_json::Value::Object(entries)) = read_json(&paths.worktree_titles_file()) else {
        return BTreeMap::new();
    };
    entries
        .into_iter()
        .filter_map(|(path, entry)| {
            let entry: WorktreeTitle = serde_json::from_value(entry).ok()?;
            let title = clean(&entry.title)?;
            Some((path, WorktreeTitle { title, by: entry.by }))
        })
        .collect()
}

/// Read the titles, let `change` alter them, and write them back if it says
/// it did, holding a lock file from the read to the write: the app and
/// every agent's `tempest` may be changing them at once, and each would
/// otherwise write back what it read and lose the others' changes.
fn update<T>(
    paths: &Paths,
    change: impl FnOnce(&mut BTreeMap<String, WorktreeTitle>) -> (T, bool),
) -> std::io::Result<T> {
    let file = paths.worktree_titles_file();
    if let Some(folder) = file.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(file.with_extension("lock"))?;
    // Not for ever: a writer stuck with the lock must not stop every other.
    // Better to report this change as not made than to make it without the
    // lock and lose someone else's.
    let give_up = Instant::now() + Duration::from_secs(2);
    while lock.try_lock().is_err() {
        if Instant::now() >= give_up {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the titles are being changed by something else",
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut titles = load(paths);
    let (result, changed) = change(&mut titles);
    if changed {
        write_atomic(&file, &to_pretty_json(&titles))?;
    }
    Ok(result)
}

/// Give a worktree a title, or with `None` (or nothing but white space)
/// take it away. An agent's title does not replace a person's.
pub fn set(
    paths: &Paths,
    worktree_path: &str,
    title: Option<&str>,
    by: TitleSource,
) -> std::io::Result<TitleOutcome> {
    let title = title.and_then(clean);
    update(paths, |titles| {
        if by == TitleSource::Agent
            && let Some(kept) =
                titles.get(worktree_path).filter(|kept| kept.by == TitleSource::User)
        {
            return (TitleOutcome::KeptUsers(kept.title.clone()), false);
        }
        let before = titles.get(worktree_path).map(|kept| kept.title.clone());
        let written = match &title {
            Some(title) => {
                let entry = WorktreeTitle { title: title.clone(), by };
                titles.insert(worktree_path.to_owned(), entry.clone()) != Some(entry)
            }
            None => titles.remove(worktree_path).is_some(),
        };
        // Whether what is shown changed: the same words from someone else
        // change only who gave them.
        let changed = before != title;
        (TitleOutcome::Set { title, changed }, written)
    })
}

/// Keep a worktree's title when its directory moves. Anything left at the
/// new path, from a worktree that was there once, goes.
pub fn move_path(paths: &Paths, old_path: &str, new_path: &str) -> std::io::Result<()> {
    update(paths, |titles| {
        let stale = titles.remove(new_path).is_some();
        let moved = titles.remove(old_path).map(|title| titles.insert(new_path.to_owned(), title));
        ((), stale || moved.is_some())
    })
}

/// Forget the title of a worktree that is gone, or of one that was at a
/// path where a new worktree is being made.
pub fn remove(paths: &Paths, worktree_path: &str) -> std::io::Result<()> {
    update(paths, |titles| ((), titles.remove(worktree_path).is_some()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_are_kept_as_one_short_line() {
        assert_eq!(clean("  Fix   the\tlogin\nbug \u{1b}"), Some("Fix the login bug".into()));
        assert_eq!(clean(" \n "), None);
        assert_eq!(clean(&"é".repeat(200)).unwrap().chars().count(), MAX_TITLE_CHARS);
    }

    #[test]
    fn a_title_is_set_moved_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        assert!(load(&paths).is_empty());

        let set_by = |path: &str, title: Option<&str>, by| set(&paths, path, title, by).unwrap();
        assert_eq!(
            set_by("/ws/a", Some(" Login  bug "), TitleSource::Agent),
            TitleOutcome::Set { title: Some("Login bug".into()), changed: true }
        );
        assert_eq!(
            set_by("/ws/a", Some("Login bug"), TitleSource::Agent),
            TitleOutcome::Set { title: Some("Login bug".into()), changed: false },
            "the same title again is no change"
        );
        // One agent's title gives way to another's, and to a person's.
        set_by("/ws/a", Some("Login bug, round two"), TitleSource::Agent);
        set_by("/ws/a", Some("Mine"), TitleSource::User);
        // But a person's stays when an agent asks, until the person clears it.
        assert_eq!(
            set_by("/ws/a", Some("Agent's idea"), TitleSource::Agent),
            TitleOutcome::KeptUsers("Mine".into())
        );
        assert_eq!(
            set_by("/ws/a", None, TitleSource::Agent),
            TitleOutcome::KeptUsers("Mine".into())
        );
        assert_eq!(
            load(&paths)["/ws/a"],
            WorktreeTitle { title: "Mine".into(), by: TitleSource::User }
        );

        // A move replaces whatever a worktree long gone left at the new path.
        set_by("/ws/b", Some("Stale"), TitleSource::User);
        move_path(&paths, "/ws/a", "/ws/b").unwrap();
        assert_eq!(load(&paths).keys().collect::<Vec<_>>(), ["/ws/b"]);
        assert_eq!(load(&paths)["/ws/b"].title, "Mine");

        assert_eq!(
            set_by("/ws/b", Some("  "), TitleSource::User),
            TitleOutcome::Set { title: None, changed: true }
        );
        assert!(load(&paths).is_empty());
        set_by("/ws/b", Some("Agent's idea"), TitleSource::Agent);
        remove(&paths, "/ws/b").unwrap();
        assert!(load(&paths).is_empty());
    }

    #[test]
    fn titles_set_at_once_from_many_places_are_all_kept() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        std::thread::scope(|scope| {
            for index in 0..16 {
                let paths = &paths;
                scope.spawn(move || {
                    let path = format!("/ws/{index}");
                    set(paths, &path, Some(&format!("Task {index}")), TitleSource::Agent).unwrap();
                });
            }
        });
        assert_eq!(load(&paths).len(), 16);
    }

    #[test]
    fn a_file_that_cannot_be_read_counts_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        std::fs::write(paths.worktree_titles_file(), "[1, 2").unwrap();
        assert!(load(&paths).is_empty());
        std::fs::write(
            paths.worktree_titles_file(),
            r#"{ "/ws/a": { "title": "Kept", "by": "user" }, "/ws/b": 3, "/ws/c": { "title": " ", "by": "agent" } }"#,
        )
        .unwrap();
        assert_eq!(load(&paths).keys().collect::<Vec<_>>(), ["/ws/a"]);
    }
}
