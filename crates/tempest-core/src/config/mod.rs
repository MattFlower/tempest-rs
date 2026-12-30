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
/// On Unix, preserves the destination file's existing permission bits when overwriting
/// an existing file (preventing a `0600` config from widening to `0644`, F4/F7).
pub fn write_atomic(path: &Path, contents: &[u8]) -> io::Result<()> {
    write_atomic_with_mode(path, contents, None)
}

/// Write a file atomically, optionally forcing a specific Unix permission mode
/// (e.g. `Some(0o600)` when persisting an unmigrated legacy credential, F4/F7).
/// When `force_mode` is `None` and `path` already exists, its existing mode is
/// preserved without a world-readable intermediate window.
pub(crate) fn write_atomic_with_mode(
    path: &Path,
    contents: &[u8],
    force_mode: Option<u32>,
) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // A name of its own for every write: two writers of one file must
    // not share a temporary, or one renames what the other is writing.
    static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let write = WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".tmp-{}-{write}", std::process::id()));
    let write_res: io::Result<()> = (|| {
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            // Preserve all 12 Unix permission + special mode bits (0o7777,
            // stripping only file-type bits) when overwriting an existing file
            // without a forced credential mode (F4/F7/F9).
            let existing_mode =
                std::fs::metadata(path).ok().map(|m| m.permissions().mode() & 0o7777);
            let target_mode = force_mode.or(existing_mode);
            let create_mode = if target_mode.is_some() { 0o600 } else { 0o666 };
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(create_mode)
                .open(&temporary)?;
            file.write_all(contents)?;
            if let Some(mode) = target_mode
                && let Err(err) = file.set_permissions(std::fs::Permissions::from_mode(mode))
            {
                if (mode & 0o7000) != 0 {
                    file.set_permissions(std::fs::Permissions::from_mode(mode & 0o777))?;
                } else {
                    return Err(err);
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = force_mode;
            let existing_perms = std::fs::metadata(path).ok().map(|m| m.permissions());
            std::fs::write(&temporary, contents)?;
            if let Some(perms) = existing_perms {
                let _ = std::fs::set_permissions(&temporary, perms);
            }
        }
        std::fs::rename(&temporary, path)
    })();
    if write_res.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    write_res
}

/// Write a sensitive file atomically with mode `0600` inside dedicated `0700`
/// subdirectories created and traversed strictly relative to verified directory
/// file descriptors (`openat(O_DIRECTORY | O_NOFOLLOW)` + `mkdirat` + `fchmod`),
/// refusing any symlink component or directory owned by another user so even
/// under a shared root (e.g. `TEMPEST_CONFIG_DIR=/tmp`), a preexisting symlink
/// can never redirect `chmod` or page publication.
pub fn write_atomic_private_under(
    root: &Path,
    subdirs: &[&str],
    file_name: &str,
    contents: &[u8],
) -> io::Result<std::path::PathBuf> {
    fn validate_component(part: &str) -> io::Result<()> {
        if part.is_empty()
            || part == "."
            || part == ".."
            || part.contains('/')
            || part.contains('\\')
            || part.contains('\0')
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid path component: {part:?}"),
            ));
        }
        Ok(())
    }

    for seg in subdirs {
        validate_component(seg)?;
    }
    validate_component(file_name)?;
    std::fs::create_dir_all(root)?;

    let mut full = root.to_path_buf();
    for seg in subdirs {
        full.push(seg);
    }
    full.push(file_name);

    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::io::Write;
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::ffi::OsStrExt;

        let c_root = CString::new(root.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in root path"))?;
        // SAFETY: `c_root` is a valid NUL-terminated path string; fd is immediately wrapped in `OwnedFd`.
        let root_fd = unsafe {
            libc::open(c_root.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC)
        };
        if root_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut dir_fd = unsafe { OwnedFd::from_raw_fd(root_fd) };
        let my_uid = unsafe { libc::geteuid() };

        for seg in subdirs {
            let c_seg = CString::new(seg.as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in directory name")
            })?;
            // SAFETY: `dir_fd` is an open directory fd and `c_seg` is a validated single path component.
            let mk = unsafe { libc::mkdirat(dir_fd.as_raw_fd(), c_seg.as_ptr(), 0o700) };
            if mk != 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EEXIST) {
                    return Err(err);
                }
            }
            // Open strictly without following symlinks.
            let next_raw = unsafe {
                libc::openat(
                    dir_fd.as_raw_fd(),
                    c_seg.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if next_raw < 0 {
                return Err(io::Error::last_os_error());
            }
            let next_fd = unsafe { OwnedFd::from_raw_fd(next_raw) };
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstat(next_fd.as_raw_fd(), &mut st) } != 0 {
                return Err(io::Error::last_os_error());
            }
            if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{seg:?} is not a directory"),
                ));
            }
            if st.st_uid != my_uid {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("{seg:?} is not owned by the current user"),
                ));
            }
            if unsafe { libc::fchmod(next_fd.as_raw_fd(), 0o700) } != 0 {
                return Err(io::Error::last_os_error());
            }
            dir_fd = next_fd;
        }

        static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let write = WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp_name = format!(".{file_name}.tmp-{}-{write}", std::process::id());
        let c_tmp = CString::new(tmp_name.as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in temp name"))?;
        let c_dst = CString::new(file_name.as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in file name"))?;

        // SAFETY: `dir_fd` is a verified owned directory fd; `O_CREAT | O_EXCL | O_NOFOLLOW`
        // guarantees a brand-new regular file created at mode 0600.
        let tmp_raw = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                c_tmp.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if tmp_raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let tmp_fd = unsafe { OwnedFd::from_raw_fd(tmp_raw) };
        let write_res = (|| -> io::Result<()> {
            if unsafe { libc::fchmod(tmp_fd.as_raw_fd(), 0o600) } != 0 {
                return Err(io::Error::last_os_error());
            }
            let mut file = std::fs::File::from(tmp_fd);
            file.write_all(contents)?;
            file.flush()?;
            Ok(())
        })();
        if let Err(err) = write_res {
            unsafe {
                libc::unlinkat(dir_fd.as_raw_fd(), c_tmp.as_ptr(), 0);
            }
            return Err(err);
        }
        if unsafe {
            libc::renameat(dir_fd.as_raw_fd(), c_tmp.as_ptr(), dir_fd.as_raw_fd(), c_dst.as_ptr())
        } != 0
        {
            let err = io::Error::last_os_error();
            unsafe {
                libc::unlinkat(dir_fd.as_raw_fd(), c_tmp.as_ptr(), 0);
            }
            return Err(err);
        }
        Ok(full)
    }

    #[cfg(not(unix))]
    {
        write_atomic(&full, contents)?;
        Ok(full)
    }
}

#[cfg(all(test, unix))]
mod private_write_tests {
    use super::{write_atomic, write_atomic_private_under};
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn write_atomic_preserves_existing_permission_and_special_mode_bits() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.json");
        std::fs::write(&file, b"v1").unwrap();
        // Set a restricted permission mode plus sticky bit (`0o1600`) when supported
        // by the filesystem; if the OS strips or rejects special bits, fall back to
        // `0o2600` or `0o600` so the test asserts exact preservation of whatever bits
        // are present on the existing file.
        let desired = if std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o1600))
            .is_ok()
            && (std::fs::metadata(&file).unwrap().permissions().mode() & 0o7777) == 0o1600
        {
            0o1600
        } else if std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o2600)).is_ok()
            && (std::fs::metadata(&file).unwrap().permissions().mode() & 0o7777) == 0o2600
        {
            0o2600
        } else {
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
            0o600
        };
        let before = std::fs::metadata(&file).unwrap().permissions().mode() & 0o7777;
        assert_eq!(before, desired);

        write_atomic(&file, b"v2").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "v2");
        let after = std::fs::metadata(&file).unwrap().permissions().mode() & 0o7777;
        assert_eq!(
            after, before,
            "write_atomic must preserve all existing mode bits (expected {before:04o}, got {after:04o})"
        );
    }

    #[test]
    fn write_atomic_private_under_creates_0700_dirs_0600_file_and_refuses_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let file = write_atomic_private_under(
            root.path(),
            &["mcp-pages", "remote", "box"],
            "page.html",
            b"<h1>Secret</h1>",
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "<h1>Secret</h1>");
        for dir in [
            root.path().join("mcp-pages"),
            root.path().join("mcp-pages/remote"),
            root.path().join("mcp-pages/remote/box"),
        ] {
            let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "expected 0700 on {}, got {mode:o}", dir.display());
        }
        let file_mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600, "expected 0600 file, got {file_mode:o}");

        // A preexisting directory symlink under a shared root must be refused
        // without altering the symlink target's permissions or writing into it.
        let shared = tempfile::tempdir().unwrap();
        let victim = tempfile::tempdir().unwrap();
        std::fs::set_permissions(victim.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(victim.path().join("keep.txt"), "untouched").unwrap();
        std::os::unix::fs::symlink(victim.path(), shared.path().join("mcp-pages")).unwrap();

        let err = write_atomic_private_under(
            shared.path(),
            &["mcp-pages", "remote", "box"],
            "page.html",
            b"<h1>No</h1>",
        )
        .unwrap_err();
        assert!(
            matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR | libc::EMLINK)),
            "unexpected symlink refusal error: {err:?}"
        );
        let victim_mode = std::fs::metadata(victim.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(victim_mode, 0o755, "symlink target permissions must stay untouched");
        assert!(!victim.path().join("remote").exists(), "must not create inside symlink target");
        assert_eq!(std::fs::read_to_string(victim.path().join("keep.txt")).unwrap(), "untouched");
    }
}

/// Read and parse a JSON file. A missing or malformed file is `None`.
pub(crate) fn read_json(path: &Path) -> Option<serde_json::Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

pub(crate) fn to_pretty_json<T: serde::Serialize>(value: &T) -> Vec<u8> {
    serde_json::to_vec_pretty(value).expect("config types serialize to JSON")
}
