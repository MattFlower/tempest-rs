//! Browser bookmarks, kept for each repository in the file tempest2
//! keeps them in: `bookmarks/<sha256 of the repository's path>.json`,
//! with `bookmarks/index.json` saying which repository each file is for.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::write_atomic;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Bookmark {
    pub id: String,
    pub url: String,
    pub label: String,
    /// When it was made, as ISO 8601.
    #[serde(default)]
    pub created_at: String,
    /// Its place in the list.
    #[serde(default)]
    pub position: Option<f64>,
}

#[derive(Serialize, Deserialize)]
struct RepoBookmarks {
    version: u32,
    #[serde(default)]
    bookmarks: Vec<Bookmark>,
}

/// An address as bookmarks compare them: scheme and host in lower case,
/// and no slash at the end of a path that is more than a slash. Anything
/// that is not an address is returned as it came.
pub fn normalize_url(raw: &str) -> String {
    let Some((scheme, rest)) = raw.split_once("://") else {
        return raw.to_owned();
    };
    if scheme.is_empty() || !scheme.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
    {
        return raw.to_owned();
    }
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, after) = rest.split_at(end);
    // Whoever is named before an `@` keeps their capitals; the host does not.
    let authority = match authority.rsplit_once('@') {
        Some((user, host)) => format!("{user}@{}", host.to_lowercase()),
        None => authority.to_lowercase(),
    };
    let tail = after.find(['?', '#']).unwrap_or(after.len());
    let (path, tail) = after.split_at(tail);
    let path = match path {
        "" => "/",
        path if path.len() > 1 && path.ends_with('/') => &path[..path.len() - 1],
        path => path,
    };
    format!("{}://{authority}{path}{tail}", scheme.to_lowercase())
}

/// Held while bookmarks are read, changed and written, so that two tabs
/// changing them at once do not each write over the other's change.
static CHANGING: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Read a repository's bookmarks, change them, and write them back, as
/// one step. Returns them as they then are. Blocks.
pub fn change(
    bookmarks_dir: &Path,
    repo_path: &str,
    change: impl FnOnce(&mut Bookmarks),
) -> Vec<Bookmark> {
    let _held = CHANGING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut bookmarks = Bookmarks::load(bookmarks_dir, repo_path);
    change(&mut bookmarks);
    bookmarks.all().to_vec()
}

/// One repository's bookmarks. Reading and writing touch the disk: keep
/// it off the main thread.
pub struct Bookmarks {
    dir: PathBuf,
    repo_path: String,
    hash: String,
    bookmarks: Vec<Bookmark>,
}

impl Bookmarks {
    /// Read a repository's bookmarks, in their order. A missing or
    /// unreadable file is an empty list.
    pub fn load(bookmarks_dir: &Path, repo_path: &str) -> Bookmarks {
        let digest = Sha256::digest(repo_path.as_bytes());
        let hash: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        let mut bookmarks = std::fs::read(bookmarks_dir.join(format!("{hash}.json")))
            .ok()
            .and_then(|raw| serde_json::from_slice::<RepoBookmarks>(&raw).ok())
            .map(|file| file.bookmarks)
            .unwrap_or_default();
        bookmarks.sort_by(|a, b| a.position.unwrap_or(0.).total_cmp(&b.position.unwrap_or(0.)));
        Bookmarks {
            dir: bookmarks_dir.to_owned(),
            repo_path: repo_path.to_owned(),
            hash,
            bookmarks,
        }
    }

    pub fn all(&self) -> &[Bookmark] {
        &self.bookmarks
    }

    /// The bookmark for an address, however the address is written.
    pub fn find_by_url(&self, url: &str) -> Option<&Bookmark> {
        let wanted = normalize_url(url);
        self.bookmarks.iter().find(|bookmark| normalize_url(&bookmark.url) == wanted)
    }

    /// Bookmarks are not worth failing over: a write that fails is dropped.
    fn save(&self) {
        let file = RepoBookmarks { version: 1, bookmarks: self.bookmarks.clone() };
        if std::fs::create_dir_all(&self.dir).is_err() {
            return;
        }
        if let Ok(text) = serde_json::to_string_pretty(&file) {
            let _ = write_atomic(&self.dir.join(format!("{}.json", self.hash)), text.as_bytes());
        }
    }

    /// Note which repository this file is for.
    fn update_index(&self) {
        let path = self.dir.join("index.json");
        let mut index = std::fs::read(&path)
            .ok()
            .and_then(|raw| {
                serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&raw).ok()
            })
            .unwrap_or_default();
        index.insert(self.hash.clone(), self.repo_path.clone().into());
        if let Ok(text) = serde_json::to_string_pretty(&index) {
            let _ = write_atomic(&path, text.as_bytes());
        }
    }

    /// Add an address at the end, unless it is there already.
    pub fn add(&mut self, url: &str, label: &str) {
        if self.find_by_url(url).is_some() {
            return;
        }
        let last =
            self.bookmarks.iter().filter_map(|bookmark| bookmark.position).fold(-1., f64::max);
        self.bookmarks.push(Bookmark {
            id: uuid::Uuid::new_v4().to_string(),
            url: normalize_url(url),
            label: label.to_owned(),
            created_at: crate::time::iso8601(crate::time::now_ms()),
            position: Some(last + 1.),
        });
        self.save();
        self.update_index();
    }

    pub fn remove(&mut self, id: &str) {
        self.bookmarks.retain(|bookmark| bookmark.id != id);
        self.save();
    }

    /// Rename a bookmark, and move it to another address unless another
    /// bookmark already has that address.
    pub fn update(&mut self, id: &str, label: &str, url: Option<&str>) {
        let url = url.map(normalize_url);
        let taken = url.as_ref().is_some_and(|url| {
            self.bookmarks.iter().any(|other| other.id != id && normalize_url(&other.url) == *url)
        });
        let Some(bookmark) = self.bookmarks.iter_mut().find(|bookmark| bookmark.id == id) else {
            return;
        };
        bookmark.label = label.to_owned();
        if let Some(url) = url.filter(|_| !taken) {
            bookmark.url = url;
        }
        self.save();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_compared_without_case_or_a_last_slash() {
        assert_eq!(normalize_url("HTTPS://Example.COM/Docs/"), "https://example.com/Docs");
        assert_eq!(normalize_url("https://example.com"), "https://example.com/");
        assert_eq!(normalize_url("https://example.com/"), "https://example.com/");
        assert_eq!(
            normalize_url("https://Me@Example.com:8080/a/?Q=1#Top"),
            "https://Me@example.com:8080/a?Q=1#Top"
        );
        assert_eq!(normalize_url("http://x.org?q=/"), "http://x.org/?q=/");
        assert_eq!(normalize_url("not an address"), "not an address");
        assert_eq!(normalize_url("://x"), "://x");
    }

    #[test]
    fn bookmarks_are_kept_in_order_in_tempest2s_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut bookmarks = Bookmarks::load(dir.path(), "/repos/one");
        assert!(bookmarks.all().is_empty());
        bookmarks.add("https://Docs.rs/regex/", "Regex");
        bookmarks.add("https://example.com", "Example");
        // The same address written another way is not added twice.
        bookmarks.add("https://docs.rs/regex", "Again");
        let labels: Vec<&str> = bookmarks.all().iter().map(|b| b.label.as_str()).collect();
        assert_eq!(labels, ["Regex", "Example"]);
        assert_eq!(bookmarks.all()[0].url, "https://docs.rs/regex");
        assert_eq!(bookmarks.find_by_url("HTTPS://docs.rs/regex/").unwrap().label, "Regex");

        // The file is named for the repository, and the index says so.
        let files: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(files.len(), 2, "{files:?}");
        let index = std::fs::read_to_string(dir.path().join("index.json")).unwrap();
        assert!(index.contains("/repos/one"));
        let name = files.iter().find(|name| *name != "index.json").unwrap();
        assert_eq!(name.len(), 64 + ".json".len());
        let written = std::fs::read_to_string(dir.path().join(name)).unwrap();
        assert!(
            written.contains("\"version\": 1") && written.contains("\"createdAt\""),
            "{written}"
        );

        // Renamed and moved; but not onto another bookmark's address.
        let (first, second) = (bookmarks.all()[0].id.clone(), bookmarks.all()[1].id.clone());
        bookmarks.update(&first, "Regex docs", Some("https://docs.rs/regex/latest/"));
        bookmarks.update(&second, "Example!", Some("https://docs.rs/regex/latest"));
        let again = Bookmarks::load(dir.path(), "/repos/one");
        assert_eq!(again.all()[0].label, "Regex docs");
        assert_eq!(again.all()[0].url, "https://docs.rs/regex/latest");
        assert_eq!(
            (again.all()[1].label.as_str(), again.all()[1].url.as_str()),
            ("Example!", "https://example.com/")
        );

        bookmarks.remove(&first);
        assert_eq!(Bookmarks::load(dir.path(), "/repos/one").all().len(), 1);
        // Another repository has its own.
        assert!(Bookmarks::load(dir.path(), "/repos/two").all().is_empty());
    }

    #[test]
    fn a_file_from_tempest2_is_read_in_position_order() {
        let dir = tempfile::tempdir().unwrap();
        let empty = Bookmarks::load(dir.path(), "/r");
        let file = dir.path().join(format!("{}.json", empty.hash));
        std::fs::write(
            &file,
            r#"{"version":1,"bookmarks":[
                {"id":"b","url":"https://b.test/","label":"B","createdAt":"2026-01-01T00:00:00.000Z","position":2},
                {"id":"a","url":"https://a.test/","label":"A","createdAt":"2026-01-01T00:00:00.000Z","position":1},
                {"id":"c","url":"https://c.test/","label":"C"}]}"#,
        )
        .unwrap();
        let read = Bookmarks::load(dir.path(), "/r");
        let ids: Vec<&str> = read.all().iter().map(|b| b.id.as_str()).collect();
        assert_eq!(ids, ["c", "a", "b"]);
        std::fs::write(&file, "nonsense").unwrap();
        assert!(Bookmarks::load(dir.path(), "/r").all().is_empty());
    }
}
