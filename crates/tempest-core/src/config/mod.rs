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
pub(crate) fn write_atomic(path: &Path, contents: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".tmp-{}", std::process::id()));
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
