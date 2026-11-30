//! Where a daemon keeps its files:
//!
//! ```text
//! <tempest dir>/daemon/<channel>/ptyd-<build>.{sock,hook.sock,json,lock,log}
//! ```
//!
//! `channel` keeps development builds and the installed app apart. `build`
//! names a generation of the daemon's code, so an updated app starts its
//! own daemon instead of talking to stale code.
//!
//! FROZEN: the info file's name and its `pid`, `token` and `socketPath`.

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// macOS limits `sun_path` to 104 bytes including the terminator.
const MAX_SOCKET_PATH_BYTES: usize = 100;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonPaths {
    pub dir: PathBuf,
    pub socket_path: PathBuf,
    /// The socket agents' hook commands connect to.
    pub hook_socket_path: PathBuf,
    pub info_path: PathBuf,
    pub lock_path: PathBuf,
    pub log_path: PathBuf,
}

/// The contents of `ptyd-<build>.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonInfo {
    pub pid: u32,
    #[serde(default)]
    pub protocol: u32,
    #[serde(default)]
    pub build: String,
    pub token: String,
    pub socket_path: String,
    #[serde(default)]
    pub started_at: String,
}

/// The directory for one channel's daemons.
pub fn daemon_dir(tempest_dir: &Path, channel: &str) -> PathBuf {
    let safe: String = channel
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    tempest_dir
        .join("daemon")
        .join(if safe.is_empty() { "dev" } else { &safe })
}

pub fn fallback_socket_dir() -> PathBuf {
    // SAFETY: getuid has no preconditions and cannot fail.
    PathBuf::from(format!("/tmp/tempest-{}", unsafe { libc::getuid() }))
}

fn short_hash(text: &str, hex_digits: usize) -> String {
    let digest = Sha256::digest(text.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    hex[..hex_digits].to_owned()
}

pub fn daemon_paths(dir: &Path, build: &str) -> DaemonPaths {
    let base = format!("ptyd-{build}");
    let mut socket_path = dir.join(format!("{base}.sock"));
    let mut hook_socket_path = dir.join(format!("{base}.hook.sock"));
    if hook_socket_path.as_os_str().len() > MAX_SOCKET_PATH_BYTES {
        // Deep data directories overflow sun_path; put the sockets somewhere short.
        let dir_hash = short_hash(&dir.to_string_lossy(), 10);
        socket_path = fallback_socket_dir().join(format!("ptyd-{dir_hash}-{build}.sock"));
        hook_socket_path = fallback_socket_dir().join(format!("ptyd-{dir_hash}-{build}.hook.sock"));
    }
    DaemonPaths {
        dir: dir.to_owned(),
        socket_path,
        hook_socket_path,
        info_path: dir.join(format!("{base}.json")),
        lock_path: dir.join(format!("{base}.lock")),
        log_path: dir.join(format!("{base}.log")),
    }
}

/// The name of a daemon generation: the protocol version and a hash of the
/// daemon's own executable.
pub fn daemon_build(protocol: u32, executable: &[u8]) -> String {
    let digest = Sha256::digest(executable);
    let hex: String = digest
        .iter()
        .take(6)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("p{protocol}-{hex}")
}

/// Create `dir` and make sure it is a real directory owned by this user
/// with mode 0700, so no other local user can plant a socket directory.
pub fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    let refuse = |why: String| std::io::Error::other(why);
    std::fs::create_dir_all(dir)?;
    let metadata = std::fs::symlink_metadata(dir)?;
    if !metadata.is_dir() {
        return Err(refuse(format!(
            "Refusing to use non-directory or symlink path: {}",
            dir.display()
        )));
    }
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    if metadata.uid() != uid {
        return Err(refuse(format!(
            "Refusing to use directory owned by uid {}: {}",
            metadata.uid(),
            dir.display()
        )));
    }
    if metadata.mode() & 0o077 != 0 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        if std::fs::symlink_metadata(dir)?.mode() & 0o077 != 0 {
            return Err(refuse(format!(
                "Directory permissions are not 0700: {}",
                dir.display()
            )));
        }
    }
    Ok(())
}

/// Whether a process exists. One owned by another user counts.
pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    // SAFETY: signal 0 only checks for existence and permission.
    let result = unsafe { libc::kill(pid as i32, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Every daemon info file in a channel directory, with what it says.
pub fn list_daemons(dir: &Path) -> Vec<(PathBuf, DaemonInfo)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<(PathBuf, DaemonInfo)> = entries
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("ptyd-") && name.ends_with(".json"))
        })
        .filter_map(|path| {
            let info = serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
            Some((path, info))
        })
        .collect();
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout() {
        let dir = daemon_dir(Path::new("/data/tempest"), "stable");
        assert_eq!(dir, Path::new("/data/tempest/daemon/stable"));
        assert_eq!(
            daemon_dir(Path::new("/d"), "../evil name"),
            Path::new("/d/daemon/___evil_name")
        );
        assert_eq!(daemon_dir(Path::new("/d"), ""), Path::new("/d/daemon/dev"));

        let paths = daemon_paths(&dir, "p1-abc");
        assert_eq!(paths.socket_path, dir.join("ptyd-p1-abc.sock"));
        assert_eq!(paths.hook_socket_path, dir.join("ptyd-p1-abc.hook.sock"));
        assert_eq!(paths.info_path, dir.join("ptyd-p1-abc.json"));
        assert_eq!(paths.lock_path, dir.join("ptyd-p1-abc.lock"));
        assert_eq!(paths.log_path, dir.join("ptyd-p1-abc.log"));
    }

    #[test]
    fn long_directories_get_short_socket_paths() {
        let deep = PathBuf::from(format!("/tmp/{}", "x".repeat(120)));
        let paths = daemon_paths(&deep, "p1-abc");
        assert!(paths.socket_path.starts_with(fallback_socket_dir()));
        assert!(paths.hook_socket_path.as_os_str().len() <= MAX_SOCKET_PATH_BYTES);
        // The other files stay with the data.
        assert!(paths.info_path.starts_with(&deep));
        // Two directories never share a socket.
        let other = daemon_paths(
            &PathBuf::from(format!("/tmp/{}", "y".repeat(120))),
            "p1-abc",
        );
        assert_ne!(paths.socket_path, other.socket_path);
    }

    #[test]
    fn builds_name_the_code() {
        let build = daemon_build(1, b"some executable");
        assert!(build.starts_with("p1-") && build.len() == 15, "{build}");
        assert_eq!(build, daemon_build(1, b"some executable"));
        assert_ne!(build, daemon_build(1, b"other executable"));
        assert_ne!(build, daemon_build(2, b"some executable"));
    }

    #[test]
    fn private_directories() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path().join("a/b");
        ensure_private_dir(&dir).unwrap();
        assert_eq!(dir.metadata().unwrap().mode() & 0o777, 0o700);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        ensure_private_dir(&dir).unwrap();
        assert_eq!(dir.metadata().unwrap().mode() & 0o777, 0o700);

        let link = scratch.path().join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(ensure_private_dir(&link).is_err());
        let file = scratch.path().join("file");
        std::fs::write(&file, "").unwrap();
        assert!(ensure_private_dir(&file).is_err());
    }

    #[test]
    fn pids_and_info_files() {
        assert!(is_pid_alive(std::process::id()));
        assert!(!is_pid_alive(0));
        assert!(
            is_pid_alive(1),
            "launchd belongs to root, which still counts"
        );

        let scratch = tempfile::tempdir().unwrap();
        // tempest2's info file is read as it is.
        std::fs::write(
            scratch.path().join("ptyd-p1-old.json"),
            r#"{ "pid": 7, "protocol": 1, "build": "p1-old", "token": "t", "socketPath": "/s", "startedAt": "then" }"#,
        )
        .unwrap();
        // The frozen fields are enough.
        std::fs::write(
            scratch.path().join("ptyd-p9-new.json"),
            r#"{ "pid": 8, "token": "u", "socketPath": "/n" }"#,
        )
        .unwrap();
        std::fs::write(scratch.path().join("ptyd-broken.json"), "{").unwrap();
        std::fs::write(scratch.path().join("unrelated.json"), "{}").unwrap();
        let found = list_daemons(scratch.path());
        let summary: Vec<(u32, &str)> = found
            .iter()
            .map(|(_, info)| (info.pid, info.socket_path.as_str()))
            .collect();
        assert_eq!(summary, [(7, "/s"), (8, "/n")]);
        assert!(list_daemons(&scratch.path().join("missing")).is_empty());
    }
}
