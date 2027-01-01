//! What the notifier keeps on disk, beside the daemon's other files: the
//! settings, the key, and what was told. No text of a notification, and no
//! name of an agent's worktree, is in any of them.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tempest_core::companion::Files;
use tempest_core::companion::store::{
    base64_decode, base64_encode, hex, is_private, random, write_private,
};

use super::decide::Told;
use super::post::{Kept, PostBook};
use super::seal::{KEY_BYTES, key_id};
use crate::api::{LoggedNotice, NotificationKey, QuietHours};
use crate::tls::keep_out_of_backups;

fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn write<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    let text = serde_json::to_vec_pretty(value).map_err(std::io::Error::other)?;
    write_private(path, &text)
}

/// `notifications.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Chosen {
    pub on: bool,
    pub needs_input: bool,
    pub finished: bool,
    pub exited: bool,
    pub quiet_hours: QuietHours,
    /// The name of the zone that marks this Mac's iCloud account. Made
    /// when notifications are first turned on.
    pub marker: Option<String>,
}

impl Default for Chosen {
    fn default() -> Chosen {
        Chosen {
            on: false,
            needs_input: true,
            finished: true,
            exited: false,
            quiet_hours: QuietHours {
                on: false,
                start: "22:00".into(),
                end: "07:00".into(),
                time_zone: None,
            },
            marker: None,
        }
    }
}

/// `notices.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Book {
    /// Absent when notifications were off.
    pub told: Option<Told>,
    pub notices: Vec<Kept>,
    pub log: Vec<LoggedNotice>,
}

impl Book {
    pub fn post(&self) -> PostBook {
        PostBook { notices: self.notices.clone(), log: self.log.clone() }
    }
}

/// `notify-key.json`.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct KeyFile {
    key: String,
    /// The phones that were given it.
    given: BTreeSet<String>,
}

pub struct Store {
    files: Files,
}

impl Store {
    pub fn new(files: Files) -> Store {
        Store { files }
    }

    pub fn files(&self) -> &Files {
        &self.files
    }

    fn at(&self, name: &str) -> PathBuf {
        self.files.dir().join(name)
    }

    pub fn chosen(&self) -> Chosen {
        read(&self.at("notifications.json")).unwrap_or_default()
    }

    pub fn save_chosen(&self, chosen: &Chosen) -> std::io::Result<()> {
        self.files.ensure_dir()?;
        write(&self.at("notifications.json"), chosen)
    }

    pub fn book(&self) -> Book {
        read(&self.at("notices.json")).unwrap_or_default()
    }

    pub fn save_book(&self, book: &Book) -> std::io::Result<()> {
        self.files.ensure_dir()?;
        write(&self.at("notices.json"), book)
    }

    fn key_path(&self) -> PathBuf {
        self.at("notify-key.json")
    }

    /// The key as it is kept. One that others could have read is not
    /// used again.
    fn kept_key(&self) -> Option<([u8; KEY_BYTES], BTreeSet<String>)> {
        let path = self.key_path();
        if !is_private(&path).ok()? {
            return None;
        }
        let file: KeyFile = read(&path)?;
        Some((base64_decode(&file.key)?.try_into().ok()?, file.given))
    }

    fn keep_key(&self, key: &[u8; KEY_BYTES], given: BTreeSet<String>) -> std::io::Result<()> {
        self.files.ensure_dir()?;
        write(&self.key_path(), &KeyFile { key: base64_encode(key), given })?;
        keep_out_of_backups(&self.key_path());
        Ok(())
    }

    /// The phones that are paired. `None` when the file cannot be read, so
    /// that a passing trouble does not look like everybody having left.
    fn paired(&self) -> Option<BTreeSet<String>> {
        let phones = self.files.read_phones().ok()?;
        Some(phones.into_iter().map(|phone| phone.id).collect())
    }

    pub fn nobody_is_paired(&self) -> bool {
        self.paired().is_some_and(|phones| phones.is_empty())
    }

    /// The key to seal with now: another one if a phone that had the last
    /// was removed. Made if there is none.
    pub fn key(&self) -> std::io::Result<[u8; KEY_BYTES]> {
        self.key_and_given().map(|(key, _)| key)
    }

    /// The key, and who was given that one: read together, so that nobody
    /// who has it is forgotten.
    fn key_and_given(&self) -> std::io::Result<([u8; KEY_BYTES], BTreeSet<String>)> {
        // Who is paired cannot be told: a removed phone may have it.
        let paired = self.paired().ok_or_else(|| std::io::Error::other("phones.json"))?;
        match self.kept_key() {
            Some((key, given)) if given.is_subset(&paired) => Ok((key, given)),
            _ => {
                let key = random();
                self.keep_key(&key, BTreeSet::new())?;
                Ok((key, BTreeSet::new()))
            }
        }
    }

    /// The key, for a phone that is paired.
    pub fn key_for(&self, phone: &str) -> std::io::Result<NotificationKey> {
        // Removed while it was asking.
        if !self.paired().is_some_and(|paired| paired.contains(phone)) {
            return Err(std::io::Error::other("this phone is not paired"));
        }
        let (key, mut given) = self.key_and_given()?;
        // Written down before it is given.
        if given.insert(phone.to_owned()) {
            self.keep_key(&key, given)?;
        }
        Ok(NotificationKey { key_id: key_id(&key), key: base64_encode(&key) })
    }

    /// The name of the key there is, if there is one.
    pub fn key_id(&self) -> Option<String> {
        self.kept_key()?;
        self.key().ok().map(|key| key_id(&key))
    }
}

/// A random name for a record or a thread.
pub fn name() -> String {
    hex(&random::<16>())
}

/// A random name for this Mac's zone.
pub fn marker() -> String {
    format!("mac-{}", hex(&random::<8>()))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use tempest_core::companion::store::Phone;
    use tempest_core::config::Paths;

    use super::*;

    fn store(phones: &[&str]) -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::of(&Paths::new(dir.path()));
        files.ensure_dir().unwrap();
        pair(&files, phones);
        (dir, Store::new(files))
    }

    fn pair(files: &Files, phones: &[&str]) {
        let phone = |id: &&str| Phone {
            id: (*id).into(),
            name: "Phone".into(),
            public_key: String::new(),
            paired_at: 0,
        };
        files.update_phones(|all| all.extend(phones.iter().map(phone))).unwrap();
    }

    #[test]
    fn every_phone_gets_the_same_key_and_it_changes_when_one_is_removed() {
        let (_dir, store) = store(&["a", "b", "c"]);
        assert_eq!(store.key_id(), None, "none until it is wanted");
        let first = store.key_for("a").unwrap();
        assert_eq!(store.key_for("b").unwrap(), first);
        assert_eq!(store.key_id().as_deref(), Some(first.key_id.as_str()));
        // One that never had it goes: nothing to change.
        store.files().remove_phone("c").unwrap();
        assert_eq!(store.key_for("a").unwrap(), first);
        // One that had it goes, with nobody watching.
        store.files().remove_phone("b").unwrap();
        let next = store.key().unwrap();
        assert_ne!(base64_encode(&next), first.key);
        assert_eq!(store.key_for("a").unwrap().key, base64_encode(&next));
        assert!(store.key_for("b").is_err(), "a removed phone that was still asking");
        // Paired again, it gets the new one, and the old is not back.
        pair(store.files(), &["b"]);
        assert_eq!(store.key_for("b").unwrap().key, base64_encode(&next));
    }

    #[test]
    fn the_key_is_private_and_one_others_could_read_is_not_used() {
        let (_dir, store) = store(&["a"]);
        let first = store.key_for("a").unwrap();
        assert!(is_private(&store.key_path()).unwrap());
        assert!(!format!("{first:?}").contains(&first.key), "nor is it in a debug print");
        let open = std::fs::Permissions::from_mode(0o644);
        std::fs::set_permissions(store.key_path(), open).unwrap();
        assert_ne!(store.key_for("a").unwrap().key, first.key);
        assert!(is_private(&store.key_path()).unwrap());
    }

    #[test]
    fn with_the_phones_unreadable_nothing_is_sealed_and_nobody_has_left() {
        let (_dir, store) = store(&["a"]);
        store.key_for("a").unwrap();
        std::fs::write(store.files().phones(), b"nonsense").unwrap();
        assert!(store.key().is_err());
        assert!(!store.nobody_is_paired());
        std::fs::remove_file(store.files().phones()).unwrap();
        assert!(store.nobody_is_paired());
    }
}
