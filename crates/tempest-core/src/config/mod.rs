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

/// Create a dedicated private directory (`0700` on Unix) without altering the
/// permissions of preexisting unrelated ancestor directories.
pub fn create_private_dir_all(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)?;
    }
    Ok(())
}

/// Write a sensitive file atomically with mode `0600` from creation (never
/// inheriting a permissive process umask) inside a `0700` parent directory.
pub fn write_atomic_private(path: &Path, contents: &[u8]) -> io::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        create_private_dir_all(parent)?;
    }
    static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let write = WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".tmp-{}-{write}", std::process::id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let write_res = (|| -> io::Result<()> {
        let mut file = opts.open(&temporary)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(contents)?;
        file.flush()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&temporary);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&temporary, path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(err);
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod private_write_tests {
    use super::write_atomic_private;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn write_atomic_private_creates_0700_dir_and_0600_file() {
        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join("remote").join("box");
        let file = nested.join("page.html");
        write_atomic_private(&file, b"<h1>Secret</h1>").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "<h1>Secret</h1>");
        let dir_mode = std::fs::metadata(&nested).unwrap().permissions().mode() & 0o777;
        let file_mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "expected 0700 dir, got {dir_mode:o}");
        assert_eq!(file_mode, 0o600, "expected 0600 file, got {file_mode:o}");
    }
}

/// Read and parse a JSON file. A missing or malformed file is `None`.
pub(crate) fn read_json(path: &Path) -> Option<serde_json::Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

pub(crate) fn to_pretty_json<T: serde::Serialize>(value: &T) -> Vec<u8> {
    serde_json::to_vec_pretty(value).expect("config types serialize to JSON")
}
