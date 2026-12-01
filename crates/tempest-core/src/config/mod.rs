//! Configuration files under the Tempest data directory.

mod app_config;
mod path_resolver;
mod paths;
mod repo_settings;

pub use app_config::*;
pub use path_resolver::*;
pub use paths::*;
pub use repo_settings::*;

use std::io;
use std::path::Path;

/// Write a file by way of a temporary sibling, so a crash never leaves it half-written.
pub fn write_atomic(path: &Path, contents: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // A name of its own for every write: two writers of one file must
    // not share a temporary, or one renames what the other is writing.
    static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let write = WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".tmp-{}-{write}", std::process::id()));
    std::fs::write(&temporary, contents)?;
    std::fs::rename(&temporary, path)
}

/// Read and parse a JSON file. A missing or malformed file is `None`.
pub(crate) fn read_json(path: &Path) -> Option<serde_json::Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

pub(crate) fn to_pretty_json<T: serde::Serialize>(value: &T) -> Vec<u8> {
    serde_json::to_vec_pretty(value).expect("config types serialize to JSON")
}
