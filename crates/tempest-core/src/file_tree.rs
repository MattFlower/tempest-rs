//! The file tree in the sidebar: listing a directory, noticing when a
//! worktree's files change, and creating and deleting files.
//!
//! Everything here touches the disk, so call it off the main thread.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use notify::{RecursiveMode, Watcher};

/// Directories shown dimmed whatever `.gitignore` says, and never watched:
/// dependencies, build output, version control's own data.
pub const DEFAULT_IGNORED_DIRS: [&str; 14] = [
    "node_modules",
    ".git",
    ".jj",
    "dist",
    "build",
    ".next",
    ".cache",
    ".turbo",
    "coverage",
    "__pycache__",
    ".venv",
    "target",
    ".idea",
    ".vscode",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub full_path: String,
    /// A symbolic link is listed as a file, whatever it points at, so a
    /// link to a parent cannot make the tree endless.
    pub is_directory: bool,
    pub is_symlink: bool,
    /// Matched by `.gitignore` or `.jj-ignore`, or one of the directories
    /// ignored by default. Shown dimmed, not hidden.
    pub is_ignored: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FsError {
    #[error("Not found")]
    NotFound,
    #[error("Permission denied")]
    Permission,
    #[error("Not a directory")]
    NotADirectory,
    #[error("{0}")]
    Exists(&'static str),
    #[error("{0}")]
    InvalidName(&'static str),
    #[error("{0}")]
    Other(String),
}

impl From<std::io::Error> for FsError {
    fn from(error: std::io::Error) -> Self {
        match error.kind() {
            std::io::ErrorKind::NotFound => FsError::NotFound,
            std::io::ErrorKind::PermissionDenied => FsError::Permission,
            std::io::ErrorKind::NotADirectory => FsError::NotADirectory,
            _ => FsError::Other(error.to_string()),
        }
    }
}

/// The ignore rules that apply inside `dir`: every `.gitignore` and
/// `.jj-ignore` from the worktree down to it.
fn ignore_rules(worktree: &Path, dir: &Path) -> Gitignore {
    let mut builder = GitignoreBuilder::new(worktree);
    let mut chain = vec![worktree.to_owned()];
    if let Ok(below) = dir.strip_prefix(worktree) {
        let mut current = worktree.to_owned();
        for part in below.components() {
            current.push(part);
            chain.push(current.clone());
        }
    }
    for folder in chain {
        for name in [".gitignore", ".jj-ignore"] {
            let file = folder.join(name);
            if file.is_file() {
                // A file with a bad line still contributes its good ones.
                let _ = builder.add(file);
            }
        }
    }
    builder.build().unwrap_or_else(|_| Gitignore::empty())
}

/// Sort directory entries: directories first, then files, each in name order.
pub fn sort_entries(entries: &mut [DirEntry]) {
    entries.sort_by(|a, b| {
        (!a.is_directory, a.name.to_lowercase(), &a.name).cmp(&(
            !b.is_directory,
            b.name.to_lowercase(),
            &b.name,
        ))
    });
}

/// The children of a directory: directories first, then files, each in
/// name order. With a worktree, ignored entries are marked.
pub fn list_dir(dir: &Path, worktree: Option<&Path>) -> Result<Vec<DirEntry>, FsError> {
    let rules = worktree.map(|worktree| ignore_rules(worktree, dir));
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let Ok(entry) = entry else {
            continue;
        };
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        let is_symlink = kind.is_symlink();
        let is_directory = !is_symlink && kind.is_dir();
        let by_default = is_directory && DEFAULT_IGNORED_DIRS.contains(&name.as_str());
        let by_rule = rules.as_ref().is_some_and(|rules| {
            rules.matched_path_or_any_parents(&path, is_directory).is_ignore()
        });
        entries.push(DirEntry {
            full_path: path.to_string_lossy().into_owned(),
            name,
            is_directory,
            is_symlink,
            is_ignored: by_default || by_rule,
        });
    }
    sort_entries(&mut entries);
    Ok(entries)
}

// --- Creating and deleting ---

pub fn validate_name(name: &str) -> Result<(), FsError> {
    if name.trim().is_empty() {
        return Err(FsError::InvalidName("Name is required"));
    }
    if name == "." || name == ".." {
        return Err(FsError::InvalidName("Invalid name"));
    }
    // Nothing that would leave the directory, and no spaces, as in tempest2.
    if name.contains(['\\', '/', ' ']) {
        return Err(FsError::InvalidName("Name contains invalid characters"));
    }
    Ok(())
}

/// Create an empty file. Fails if anything is already there.
pub fn create_file(dir: &Path, name: &str) -> Result<PathBuf, FsError> {
    validate_name(name)?;
    let target = dir.join(name);
    if target.symlink_metadata().is_ok() {
        return Err(FsError::Exists("File already exists"));
    }
    std::fs::OpenOptions::new().write(true).create_new(true).open(&target)?;
    Ok(target)
}

/// Create a directory. Fails if anything is already there.
pub fn create_directory(dir: &Path, name: &str) -> Result<PathBuf, FsError> {
    validate_name(name)?;
    let target = dir.join(name);
    if target.symlink_metadata().is_ok() {
        return Err(FsError::Exists("A file or folder with that name exists"));
    }
    std::fs::create_dir(&target)?;
    Ok(target)
}

/// Move a file or directory to the Trash, where it can be recovered.
pub fn move_to_trash(target: &Path) -> Result<(), FsError> {
    target.symlink_metadata()?;
    let output = if cfg!(target_os = "macos") {
        // Finder does the moving, directories included. The path is handed
        // over as an argument, never written into the script.
        std::process::Command::new("/usr/bin/osascript")
            .args([
                "-e",
                "on run argv",
                "-e",
                "tell application \"Finder\" to delete POSIX file (item 1 of argv)",
                "-e",
                "end run",
            ])
            .arg(target)
            .output()
    } else {
        // The desktop's trash (the freedesktop.org one), through GLib's
        // `gio`, which nearly every desktop has, or trash-cli's `trash-put`.
        match std::process::Command::new("gio").arg("trash").arg("--").arg(target).output() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::process::Command::new("trash-put").arg("--").arg(target).output().map_err(
                    |error| match error.kind() {
                        std::io::ErrorKind::NotFound => std::io::Error::other(
                            "Moving to the trash needs gio (GLib) or trash-put (trash-cli)",
                        ),
                        _ => error,
                    },
                )
            }
            other => other,
        }
    }
    .map_err(|error| FsError::Other(error.to_string()))?;
    if output.status.success() {
        return Ok(());
    }
    let reason = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    Err(FsError::Other(if reason.is_empty() { "Delete failed".to_owned() } else { reason }))
}

// --- Watching ---

/// How long a directory must be quiet before its change is reported, so a
/// burst of writes is one report.
const DEBOUNCE: Duration = Duration::from_millis(100);

/// Watches a worktree for changes, for as long as it is kept.
pub struct TreeWatcher {
    // Dropping the watcher stops it, which ends the reporting thread.
    _watcher: notify::RecommendedWatcher,
}

/// Whether a path inside the worktree is under a directory nobody browses.
fn in_ignored_dir(worktree: &Path, path: &Path) -> bool {
    path.strip_prefix(worktree).is_ok_and(|below| {
        below
            .components()
            .any(|part| DEFAULT_IGNORED_DIRS.iter().any(|ignored| part.as_os_str() == *ignored))
    })
}

impl TreeWatcher {
    /// Watch `worktree` and everything under it. `on_changed` is called,
    /// on a thread of the watcher's own, with each directory whose
    /// contents changed, once it has settled.
    pub fn new(
        worktree: &Path,
        on_changed: impl Fn(PathBuf) + Send + 'static,
    ) -> Result<TreeWatcher, FsError> {
        if !worktree.is_dir() {
            return Err(FsError::NotFound);
        }
        // Events name real paths; a worktree reached through a link would
        // never match them.
        let root = worktree.canonicalize()?;
        let asked = worktree.to_owned();
        let (events, incoming) = mpsc::channel::<PathBuf>();
        let watched_root = root.clone();
        let mut watcher =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                let Ok(event) = event else {
                    return;
                };
                if matches!(event.kind, notify::EventKind::Access(_)) {
                    return;
                }
                for path in event.paths {
                    if in_ignored_dir(&watched_root, &path) {
                        continue;
                    }
                    if let Some(dir) = path.parent() {
                        let _ = events.send(dir.to_owned());
                    }
                }
            })
            .map_err(|error| FsError::Other(error.to_string()))?;
        watcher
            .watch(&root, RecursiveMode::Recursive)
            .map_err(|error| FsError::Other(error.to_string()))?;

        std::thread::spawn(move || {
            let mut pending: HashMap<PathBuf, Instant> = HashMap::new();
            loop {
                let wait = pending.values().min().map_or(Duration::from_secs(3600), |due| {
                    due.saturating_duration_since(Instant::now())
                });
                match incoming.recv_timeout(wait) {
                    Ok(dir) => {
                        pending.insert(dir, Instant::now() + DEBOUNCE);
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    // The watcher was dropped.
                    Err(RecvTimeoutError::Disconnected) => return,
                }
                let now = Instant::now();
                let due: Vec<PathBuf> = pending
                    .iter()
                    .filter(|(_, at)| **at <= now)
                    .map(|(dir, _)| dir.clone())
                    .collect();
                for dir in due {
                    pending.remove(&dir);
                    // Report it by the path the caller knows the worktree by.
                    let reported = match dir.strip_prefix(&root) {
                        Ok(below) => asked.join(below),
                        Err(_) => dir,
                    };
                    on_changed(reported);
                }
            }
        });
        Ok(TreeWatcher { _watcher: watcher })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn tree(files: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for file in files {
            let path = dir.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
        dir
    }

    fn names(entries: &[DirEntry]) -> Vec<String> {
        entries
            .iter()
            .map(|entry| {
                format!(
                    "{}{}{}",
                    entry.name,
                    if entry.is_directory { "/" } else { "" },
                    if entry.is_ignored { " (ignored)" } else { "" }
                )
            })
            .collect()
    }

    #[test]
    fn directories_come_first_and_ignored_entries_are_marked() {
        let dir = tree(&[
            "src/main.rs",
            "zeta.txt",
            "Alpha.md",
            "beta.log",
            "node_modules/x/index.js",
            "out/app.bin",
            "docs/guide.md",
            "docs/draft.tmp",
            ".gitignore",
        ]);
        std::fs::write(dir.path().join(".gitignore"), "*.log\nout/\n").unwrap();
        std::fs::write(dir.path().join("docs/.gitignore"), "*.tmp\n").unwrap();
        std::os::unix::fs::symlink(dir.path().join("src"), dir.path().join("link")).unwrap();

        let listed = list_dir(dir.path(), Some(dir.path())).unwrap();
        assert_eq!(
            names(&listed),
            [
                "docs/",
                "node_modules/ (ignored)",
                "out/ (ignored)",
                "src/",
                ".gitignore",
                "Alpha.md",
                "beta.log (ignored)",
                "link",
                "zeta.txt"
            ]
        );
        let link = listed.iter().find(|entry| entry.name == "link").unwrap();
        assert!(link.is_symlink && !link.is_directory, "a link to a directory is listed as a file");
        assert_eq!(listed[0].full_path, dir.path().join("docs").to_string_lossy());

        // A nested .gitignore applies below it, on top of the ones above.
        let docs = list_dir(&dir.path().join("docs"), Some(dir.path())).unwrap();
        assert_eq!(names(&docs), [".gitignore", "draft.tmp (ignored)", "guide.md"]);
        // Inside an ignored directory everything is ignored.
        let out = list_dir(&dir.path().join("out"), Some(dir.path())).unwrap();
        assert_eq!(names(&out), ["app.bin (ignored)"]);
        // Without a worktree only the default directories are marked.
        let plain = list_dir(dir.path(), None).unwrap();
        assert!(names(&plain).contains(&"beta.log".to_owned()));
        assert!(names(&plain).contains(&"node_modules/ (ignored)".to_owned()));
    }

    #[test]
    fn listing_failures_say_why() {
        let dir = tree(&["file.txt"]);
        assert_eq!(list_dir(&dir.path().join("missing"), None), Err(FsError::NotFound));
        assert_eq!(list_dir(&dir.path().join("file.txt"), None), Err(FsError::NotADirectory));
    }

    #[test]
    fn creating_files_and_directories() {
        let dir = tree(&["taken.txt"]);
        let made = create_file(dir.path(), "new.rs").unwrap();
        assert!(made.is_file());
        assert_eq!(create_file(dir.path(), "new.rs"), Err(FsError::Exists("File already exists")));
        assert_eq!(
            create_directory(dir.path(), "taken.txt"),
            Err(FsError::Exists("A file or folder with that name exists"))
        );
        assert!(create_directory(dir.path(), "sub").unwrap().is_dir());

        for (name, message) in [
            ("", "Name is required"),
            ("   ", "Name is required"),
            ("..", "Invalid name"),
            ("a/b", "Name contains invalid characters"),
            ("a b", "Name contains invalid characters"),
            ("a\\b", "Name contains invalid characters"),
        ] {
            assert_eq!(
                create_file(dir.path(), name),
                Err(FsError::InvalidName(message)),
                "{name:?}"
            );
            assert_eq!(
                create_directory(dir.path(), name),
                Err(FsError::InvalidName(message)),
                "{name:?}"
            );
        }
        assert_eq!(create_file(&dir.path().join("missing"), "x"), Err(FsError::NotFound));
        assert_eq!(move_to_trash(&dir.path().join("missing")), Err(FsError::NotFound));
    }

    #[test]
    fn changes_are_reported_per_directory_once_they_settle() {
        let dir = tree(&["src/a.rs", "node_modules/x/y.js"]);
        let seen = Arc::new(Mutex::new(Vec::<PathBuf>::new()));
        let log = seen.clone();
        let watcher =
            TreeWatcher::new(dir.path(), move |changed| log.lock().unwrap().push(changed)).unwrap();
        // Give the watcher a moment to start before making changes.
        std::thread::sleep(Duration::from_millis(150));

        // A burst of writes in one directory, and one in a directory nobody browses.
        for n in 0..5 {
            std::fs::write(dir.path().join(format!("src/new{n}.rs")), "x").unwrap();
        }
        std::fs::write(dir.path().join("node_modules/x/z.js"), "x").unwrap();

        let src = dir.path().join("src");
        let modules = dir.path().join("node_modules");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !seen.lock().unwrap().contains(&src) {
            assert!(
                Instant::now() < deadline,
                "the change was not reported: {:?}",
                seen.lock().unwrap()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(200));
        let reports = seen.lock().unwrap().clone();
        assert!(
            reports.iter().filter(|dir| **dir == src).count() <= 2,
            "a burst is coalesced: {reports:?}"
        );
        assert!(!reports.iter().any(|reported| reported.starts_with(&modules)), "{reports:?}");

        // Dropping the watcher stops the reports.
        drop(watcher);
        std::thread::sleep(Duration::from_millis(100));
        seen.lock().unwrap().clear();
        std::fs::write(dir.path().join("src/after.rs"), "x").unwrap();
        std::thread::sleep(Duration::from_millis(250));
        assert!(seen.lock().unwrap().is_empty());

        assert!(matches!(
            TreeWatcher::new(&dir.path().join("gone"), |_| {}),
            Err(FsError::NotFound)
        ));
    }
}
