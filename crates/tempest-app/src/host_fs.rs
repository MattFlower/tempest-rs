//! Remote filesystem and Git operations over herdr-core (`hc`) for folders
//! on SSH hosts.
//!
//! File reads and saves use herdr-core's `file.read` (paged up to 8 MiB raw)
//! and `file.write` (atomic swap, preserves permissions, follows symlinks),
//! guarded by a host-side POSIX `cksum` + writability check so same-second or
//! same-size concurrent edits and deletions are never silently overwritten.
//! Directory listing, creation, deletion, stats, and Git commands use
//! `machine.exec` with `argv` (no shell interpolation of paths or arguments),
//! verifying root containment on the host before creating or deleting entries.
//!
//! Everything here blocks on herdr-core; always call it off the main thread.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::{Mutex, RwLock};
use tempest_core::file_tree::{self, DirEntry, FsError};
use tempest_core::files::MAX_FILES;
use tempest_core::hosts::{
    self, CONTAINED_DELETE_SCRIPT, CREATE_DIR_SCRIPT, CREATE_FILE_SCRIPT, GIT_TOPLEVEL_SCRIPT,
    LIST_DIR_SCRIPT, LIST_FILES_SCRIPT, PRE_SAVE_CHECK_SCRIPT, STAT_SCRIPT,
};
use tempest_core::vcs::git_changes::GitHost;
use tempest_core::vcs::{self, VcsError};
use tempest_hc::{HcClient, HcError};

/// Raw byte cap shared by remote reads and `file.write` (8 MiB).
pub const MAX_REMOTE_BYTES: usize = 8 * 1024 * 1024;

/// Timeout for quick filesystem operations (stat, list, mkdir, touch, rm).
const FS_TIMEOUT: Duration = Duration::from_secs(20);
/// Timeout for Git commands (push, pull, fetch may talk to a remote).
const GIT_TIMEOUT: Duration = Duration::from_secs(60);

fn hc_error(machine: &str, error: HcError) -> String {
    match error.kind() {
        Some("unavailable") => format!("{machine} is out of reach."),
        Some("machine_unknown") => format!("{machine} is no longer one of the hosts."),
        Some("not_found") => "Not found".to_owned(),
        Some("not_text") => "This file is not text.".to_owned(),
        _ => error.to_string(),
    }
}

/// Version identity of a remote file: exact POSIX `cksum` (`"<crc> <len>"`)
/// computed from the bytes read or written, plus a lightweight `stat` stamp
/// (`"mtime:size:inode"` or `"missing"`) for background polling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteStamp {
    pub cksum: String,
    pub stat: Option<String>,
}

/// Outcome of a guarded remote file save.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteWriteError {
    ChangedOnDisk,
    MissingOnDisk,
    PermissionDenied,
    Other(String),
}

/// Read an entire UTF-8 text file via paged `file.read` calls up to
/// [`MAX_REMOTE_BYTES`] raw bytes, so files with heavy JSON escaping that fit
/// within the 8 MiB `file.write` cap can always be reopened.
fn read_text_paged(client: &HcClient, machine: &str, remote_path: &str) -> Result<String, String> {
    let mut text = String::new();
    let mut offset: Option<usize> = None;
    loop {
        let out = client
            .file_read_range(Some(machine), remote_path, None, offset, None)
            .map_err(|error| hc_error(machine, error))?;
        if text.len().saturating_add(out.text.len()) > MAX_REMOTE_BYTES {
            return Err("This file is too large to open here (over 8 MB).".to_owned());
        }
        text.push_str(&out.text);
        if !out.is_truncated() {
            return Ok(text);
        }
        let next = out.last.saturating_add(1);
        // Guard against a zero-progress page (e.g. a single >8 MB line).
        if offset.is_some_and(|prev| next <= prev) || out.last == 0 {
            return Err("This file is too large to open here (over 8 MB).".to_owned());
        }
        offset = Some(next);
    }
}

/// Filesystem operations on one remote machine reached through herdr-core.
/// The underlying [`HcClient`] is shared behind a lock so reconnecting to
/// herdr-core updates open views without losing their state.
#[derive(Clone)]
pub struct HostFs {
    client: Arc<RwLock<HcClient>>,
    machine: String,
}

impl HostFs {
    pub fn new(client: HcClient, machine: impl Into<String>) -> Self {
        Self { client: Arc::new(RwLock::new(client)), machine: machine.into() }
    }

    pub fn machine(&self) -> &str {
        &self.machine
    }

    /// Swap in a freshly connected client after local herdr-core restarts.
    pub fn rebind_client(&self, client: HcClient) {
        *self.client.write() = client;
    }

    fn client(&self) -> HcClient {
        self.client.read().clone()
    }

    fn exec_sh(
        &self,
        script: &str,
        args: &[&str],
        cwd: Option<&str>,
    ) -> Result<tempest_hc::ExecOutput, HcError> {
        let mut argv = Vec::with_capacity(args.len() + 4);
        argv.extend(["/bin/sh", "-c", script, "_"]);
        argv.extend_from_slice(args);
        self.client().exec_argv(Some(&self.machine), &argv, cwd, &BTreeMap::new(), None, FS_TIMEOUT)
    }

    /// List one directory on the host. Entry `full_path`s are host paths
    /// (`ssh://<machine>/<absolute>`). Marks `DEFAULT_IGNORED_DIRS` and, when
    /// inside a Git repository, `.gitignore` matches. Rejects truncated output.
    pub fn list_dir(
        &self,
        remote_dir: &str,
        remote_worktree: &str,
    ) -> Result<Vec<DirEntry>, FsError> {
        let dir_host_path = hosts::host_path(&self.machine, remote_dir)
            .ok_or_else(|| FsError::Other("Invalid remote path".to_owned()))?;
        let out = self
            .exec_sh(LIST_DIR_SCRIPT, &[remote_dir], None)
            .map_err(|error| FsError::Other(hc_error(&self.machine, error)))?;
        if out.timed_out {
            return Err(FsError::Other(format!(
                "Listing {remote_dir} on {} timed out.",
                self.machine
            )));
        }
        if out.truncated {
            return Err(FsError::Other(format!(
                "Directory listing for {remote_dir} was too large to display."
            )));
        }
        match out.code {
            Some(0) => {}
            Some(2) => return Err(FsError::NotFound),
            Some(3) => return Err(FsError::NotADirectory),
            Some(4) => return Err(FsError::Permission),
            _ => {
                let reason = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                return Err(FsError::Other(if reason.is_empty() {
                    format!("Could not list {remote_dir}")
                } else {
                    reason
                }));
            }
        }
        let raw_entries =
            hosts::parse_remote_dir_listing(&out.stdout, &dir_host_path, &HashSet::new());
        let ignored = self.git_ignored_names(remote_dir, remote_worktree, &raw_entries);
        if ignored.is_empty() {
            return Ok(raw_entries);
        }
        Ok(hosts::parse_remote_dir_listing(&out.stdout, &dir_host_path, &ignored))
    }

    /// Ask `git check-ignore` on the host which of `entries` in `remote_dir`
    /// are ignored. Returns an empty set outside a git repository or on error.
    fn git_ignored_names(
        &self,
        remote_dir: &str,
        remote_worktree: &str,
        entries: &[DirEntry],
    ) -> HashSet<String> {
        if entries.is_empty() {
            return HashSet::new();
        }
        let worktree_trimmed = remote_worktree.trim_end_matches('/');
        let dir_trimmed = remote_dir.trim_end_matches('/');
        let rel_prefix = if dir_trimmed == worktree_trimmed {
            ""
        } else if let Some(rest) =
            dir_trimmed.strip_prefix(worktree_trimmed).and_then(|r| r.strip_prefix('/'))
        {
            rest
        } else {
            return HashSet::new();
        };
        let mut stdin = Vec::new();
        for entry in entries {
            if !rel_prefix.is_empty() {
                stdin.extend_from_slice(rel_prefix.as_bytes());
                stdin.push(b'/');
            }
            stdin.extend_from_slice(entry.name.as_bytes());
            stdin.push(0);
        }
        let Ok(out) = self.client().exec_argv(
            Some(&self.machine),
            &["git", "check-ignore", "-z", "--stdin"],
            Some(remote_worktree),
            &BTreeMap::new(),
            Some(&stdin),
            FS_TIMEOUT,
        ) else {
            return HashSet::new();
        };
        if out.code != Some(0) || out.timed_out || out.truncated {
            return HashSet::new();
        }
        hosts::parse_nul_paths(&out.stdout)
            .into_iter()
            .filter_map(|path| {
                let name = if rel_prefix.is_empty() {
                    path
                } else {
                    path.strip_prefix(&format!("{rel_prefix}/"))?.to_owned()
                };
                (!name.is_empty()).then_some(name)
            })
            .collect()
    }

    /// Create an empty file in `remote_dir` inside `remote_worktree`,
    /// refusing ancestor symlinks. Returns its host path (`ssh://...`).
    pub fn create_file(
        &self,
        remote_worktree: &str,
        remote_dir: &str,
        name: &str,
    ) -> Result<String, FsError> {
        self.create_entry(remote_worktree, remote_dir, name, false)
    }

    /// Create a subdirectory in `remote_dir` inside `remote_worktree`,
    /// refusing ancestor symlinks. Returns its host path (`ssh://...`).
    pub fn create_directory(
        &self,
        remote_worktree: &str,
        remote_dir: &str,
        name: &str,
    ) -> Result<String, FsError> {
        self.create_entry(remote_worktree, remote_dir, name, true)
    }

    fn create_entry(
        &self,
        remote_worktree: &str,
        remote_dir: &str,
        name: &str,
        folder: bool,
    ) -> Result<String, FsError> {
        file_tree::validate_name(name)?;
        let Some(root_host) = hosts::host_path(&self.machine, remote_worktree) else {
            return Err(FsError::Other("Invalid remote worktree".to_owned()));
        };
        let target = hosts::join_remote_path(remote_dir, name);
        let Some(target_host) = hosts::host_path(&self.machine, &target) else {
            return Err(FsError::Other("Invalid remote path".to_owned()));
        };
        let Some(relative) = hosts::host_relative_path(&root_host, &target_host) else {
            return Err(FsError::Other("Refusing to create outside the worktree.".to_owned()));
        };
        let script = if folder { CREATE_DIR_SCRIPT } else { CREATE_FILE_SCRIPT };
        let out = self
            .exec_sh(script, &[remote_worktree, relative], None)
            .map_err(|error| FsError::Other(hc_error(&self.machine, error)))?;
        if out.timed_out {
            return Err(FsError::Other(format!("Timed out creating {name} on {}.", self.machine)));
        }
        match out.code {
            Some(0) => Ok(target_host),
            Some(2) => Err(FsError::NotFound),
            Some(17) => Err(FsError::Exists(if folder {
                "A file or folder with that name exists"
            } else {
                "File already exists"
            })),
            Some(18) => {
                Err(FsError::Other("Refusing to create inside a symbolic link.".to_owned()))
            }
            Some(22) => Err(FsError::InvalidName("Invalid path")),
            _ => {
                let reason = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                Err(FsError::Other(if reason.is_empty() {
                    "Could not create entry".to_owned()
                } else {
                    reason
                }))
            }
        }
    }

    /// Permanently remove a file, symlink, or directory strictly inside
    /// `remote_worktree`, refusing ancestor symlinks so removal cannot escape
    /// the folder.
    pub fn delete_entry(&self, remote_path: &str, remote_worktree: &str) -> Result<(), FsError> {
        let Some(root_host) = hosts::host_path(&self.machine, remote_worktree) else {
            return Err(FsError::Other("Invalid remote worktree".to_owned()));
        };
        let Some(target_host) = hosts::host_path(&self.machine, remote_path) else {
            return Err(FsError::Other("Invalid remote path".to_owned()));
        };
        let Some(relative) = hosts::host_relative_path(&root_host, &target_host) else {
            return Err(FsError::Other("Refusing to delete outside the worktree.".to_owned()));
        };
        let out = self
            .exec_sh(CONTAINED_DELETE_SCRIPT, &[remote_worktree, relative], None)
            .map_err(|error| FsError::Other(hc_error(&self.machine, error)))?;
        if out.timed_out {
            return Err(FsError::Other(format!("Timed out deleting on {}.", self.machine)));
        }
        match out.code {
            Some(0) => Ok(()),
            Some(2) => Err(FsError::NotFound),
            Some(18) => {
                Err(FsError::Other("Refusing to delete through a symbolic link.".to_owned()))
            }
            Some(22) => Err(FsError::Other("Refusing to delete outside the worktree.".to_owned())),
            _ => {
                let reason = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                Err(FsError::Other(if reason.is_empty() {
                    "Delete failed".to_owned()
                } else {
                    reason
                }))
            }
        }
    }

    /// Read a text file on the host (paged up to 8 MiB raw) and return both
    /// its text and a [`RemoteStamp`] whose checksum is computed from the exact
    /// bytes read (eliminating read-vs-stat races).
    pub fn read_file(&self, remote_path: &str) -> Result<(String, RemoteStamp), String> {
        let text = read_text_paged(&self.client(), &self.machine, remote_path)?;
        let cksum = hosts::posix_cksum(text.as_bytes());
        let stat = self.file_stat(remote_path);
        Ok((text, RemoteStamp { cksum, stat }))
    }

    /// Lightweight change stamp (`"mtime:size:inode"`, or `"missing"` when
    /// absent) for background polling. Returns `None` on transient errors.
    pub fn file_stat(&self, remote_path: &str) -> Option<String> {
        let out = self.exec_sh(STAT_SCRIPT, &[remote_path], None).ok()?;
        if out.timed_out {
            return None;
        }
        match out.code {
            Some(0) => {
                let stamp = out.text();
                (!stamp.is_empty()).then_some(stamp)
            }
            Some(2) => Some("missing".to_owned()),
            _ => None,
        }
    }

    /// Atomically write `bytes` to `remote_path` through `file.write` after
    /// verifying on the host that the file is writable, not a dangling link,
    /// and (when `expected_cksum` is `Some`) still has the exact POSIX `cksum`
    /// last read or written. Any check timeout or unexpected failure aborts the
    /// write.
    pub fn write_file_checked(
        &self,
        remote_path: &str,
        bytes: &[u8],
        expected_cksum: Option<&str>,
    ) -> Result<RemoteStamp, RemoteWriteError> {
        if bytes.len() > MAX_REMOTE_BYTES {
            return Err(RemoteWriteError::Other(format!(
                "This file is too large to save on {} (over 8 MB).",
                self.machine
            )));
        }
        let check = self
            .exec_sh(PRE_SAVE_CHECK_SCRIPT, &[remote_path, expected_cksum.unwrap_or("")], None)
            .map_err(|error| RemoteWriteError::Other(hc_error(&self.machine, error)))?;
        if check.timed_out {
            return Err(RemoteWriteError::Other(format!(
                "Timed out checking file state on {}.",
                self.machine
            )));
        }
        match check.code {
            Some(0) => {}
            Some(13) => return Err(RemoteWriteError::PermissionDenied),
            Some(21) => {
                return Err(RemoteWriteError::Other("Target is not a regular file.".to_owned()));
            }
            Some(41) => return Err(RemoteWriteError::ChangedOnDisk),
            Some(44) => return Err(RemoteWriteError::MissingOnDisk),
            Some(45) => {
                return Err(RemoteWriteError::Other(
                    "Refusing to write through a dangling symbolic link.".to_owned(),
                ));
            }
            _ => {
                let reason = String::from_utf8_lossy(&check.stderr).trim().to_owned();
                return Err(RemoteWriteError::Other(if reason.is_empty() {
                    format!("Could not verify file state on {}.", self.machine)
                } else {
                    reason
                }));
            }
        }
        self.client()
            .file_write(Some(&self.machine), remote_path, None, bytes)
            .map_err(|error| RemoteWriteError::Other(hc_error(&self.machine, error)))?;
        Ok(RemoteStamp { cksum: hosts::posix_cksum(bytes), stat: self.file_stat(remote_path) })
    }

    /// The file's last committed version on the host, for editor gutter marks.
    pub fn committed_content(&self, remote_file: &str) -> Option<String> {
        let slash = remote_file.rfind('/')?;
        let dir = if slash == 0 { "/" } else { &remote_file[..slash] };
        let name = &remote_file[slash + 1..];
        if name.is_empty() {
            return None;
        }
        let spec = format!("HEAD:./{name}");
        let out = self
            .client()
            .exec_argv(
                Some(&self.machine),
                &["git", "--literal-pathspecs", "show", &spec],
                Some(dir),
                &BTreeMap::new(),
                None,
                FS_TIMEOUT,
            )
            .ok()?;
        let code = out.code?;
        if out.timed_out || out.truncated {
            return None;
        }
        vcs::parse_committed_output(
            code,
            String::from_utf8_lossy(&out.stdout).into_owned(),
            &String::from_utf8_lossy(&out.stderr),
        )
    }

    /// Relative paths of files under `remote_worktree` for "Go to File".
    pub fn list_files(&self, remote_worktree: &str) -> Vec<String> {
        let Ok(out) = self.exec_sh(LIST_FILES_SCRIPT, &[], Some(remote_worktree)) else {
            return Vec::new();
        };
        if !out.succeeded() {
            return Vec::new();
        }
        hosts::parse_remote_file_list(&out.stdout, MAX_FILES)
    }
}

/// Runs Git commands and working-tree file access for a folder on an SSH host.
/// Verifies that the host folder is itself the Git repository root so
/// repository-relative paths reported by Git always match the folder.
#[derive(Clone)]
pub struct RemoteGit {
    client: Arc<RwLock<HcClient>>,
    machine: String,
    worktree: String,
    verified_root: Arc<Mutex<bool>>,
}

impl RemoteGit {
    pub fn new(client: HcClient, machine: impl Into<String>, worktree: impl Into<String>) -> Self {
        Self {
            client: Arc::new(RwLock::new(client)),
            machine: machine.into(),
            worktree: worktree.into(),
            verified_root: Arc::new(Mutex::new(false)),
        }
    }

    /// Swap in a freshly connected client after local herdr-core restarts.
    pub fn rebind_client(&self, client: HcClient) {
        *self.client.write() = client;
        *self.verified_root.lock() = false;
    }

    fn client(&self) -> HcClient {
        self.client.read().clone()
    }

    fn safe_relative<'a>(&self, relative: &'a str) -> Option<&'a str> {
        if relative.is_empty()
            || relative.starts_with('/')
            || relative.ends_with('/')
            || relative.split('/').any(|part| part.is_empty() || part == "..")
        {
            return None;
        }
        Some(relative)
    }

    /// Confirm that `self.worktree` is the repository's top-level directory
    /// (comparing physical paths), so repo-root paths from `git status` can
    /// never point at the wrong file inside a subdirectory.
    fn ensure_repo_root(&self) -> Result<(), VcsError> {
        if *self.verified_root.lock() {
            return Ok(());
        }
        let out = self
            .client()
            .exec_argv(
                Some(&self.machine),
                &["/bin/sh", "-c", GIT_TOPLEVEL_SCRIPT, "_", &self.worktree],
                None,
                &BTreeMap::new(),
                None,
                FS_TIMEOUT,
            )
            .map_err(|error| VcsError::new(hc_error(&self.machine, error)))?;
        if out.timed_out {
            return Err(VcsError::new(format!(
                "Checking Git repository root timed out on {}",
                self.machine
            )));
        }
        if !out.succeeded() {
            let reason = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            return Err(VcsError::new(if reason.is_empty() {
                "Not a Git repository".to_owned()
            } else {
                reason
            }));
        }
        let mut parts = out.stdout.split(|&byte| byte == 0);
        let phys = parts.next().and_then(|s| std::str::from_utf8(s).ok()).unwrap_or_default();
        let top = parts.next().and_then(|s| std::str::from_utf8(s).ok()).unwrap_or_default();
        let phys = phys.trim_end_matches('/');
        let top = top.trim_end_matches('/');
        if phys.is_empty() || top.is_empty() || phys != top {
            return Err(VcsError::new(format!(
                "This folder is inside a Git repository rooted at {top}. Add the repository root folder to use Git here."
            )));
        }
        *self.verified_root.lock() = true;
        Ok(())
    }
}

impl GitHost for RemoteGit {
    fn run_git(&self, args: &[&str]) -> Result<vcs::Output, VcsError> {
        self.ensure_repo_root()?;
        let mut argv = Vec::with_capacity(args.len() + 1);
        argv.push("git");
        argv.extend_from_slice(args);
        let out = self
            .client()
            .exec_argv(
                Some(&self.machine),
                &argv,
                Some(&self.worktree),
                &BTreeMap::new(),
                None,
                GIT_TIMEOUT,
            )
            .map_err(|error| VcsError::new(hc_error(&self.machine, error)))?;
        if out.timed_out {
            return Err(VcsError::new(format!(
                "git {} timed out on {}",
                args.join(" "),
                self.machine
            )));
        }
        if out.truncated {
            return Err(VcsError::new(format!(
                "git {} output was truncated (over 8 MB) on {}",
                args.join(" "),
                self.machine
            )));
        }
        Ok(vcs::Output {
            code: out.code.unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }

    fn read_file(&self, relative: &str) -> Option<String> {
        self.ensure_repo_root().ok()?;
        let relative = self.safe_relative(relative)?;
        let full = hosts::join_remote_path(&self.worktree, relative);
        read_text_paged(&self.client(), &self.machine, &full).ok()
    }

    fn remove_file(&self, relative: &str) -> Result<(), VcsError> {
        self.ensure_repo_root()?;
        let Some(relative) = self.safe_relative(relative) else {
            return Err(VcsError::new("Refusing to remove a path outside the worktree."));
        };
        // Remove only a single non-directory entry strictly inside the worktree
        // without traversing any ancestor symlinks.
        let out = self
            .client()
            .exec_argv(
                Some(&self.machine),
                &["/bin/sh", "-c", CONTAINED_DELETE_SCRIPT, "_", &self.worktree, relative],
                None,
                &BTreeMap::new(),
                None,
                FS_TIMEOUT,
            )
            .map_err(|error| VcsError::new(hc_error(&self.machine, error)))?;
        if out.timed_out {
            return Err(VcsError::new(format!(
                "Timed out removing {relative} on {}",
                self.machine
            )));
        }
        match out.code {
            Some(0) | Some(2) => Ok(()),
            Some(18) => Err(VcsError::new("Refusing to remove through a symbolic link.")),
            _ => {
                let reason = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                Err(VcsError::new(if reason.is_empty() {
                    format!("Could not remove {relative}")
                } else {
                    reason
                }))
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use tempest_hc::{HcClient, find_hc};

    /// A scratch local core paired with a scratch "far" core reached through a
    /// script, exactly as `AI_DOCS/ssh-hosts.md` describes.
    pub struct ScratchHost {
        pub client: HcClient,
        pub machine: String,
        _local_state: tempfile::TempDir,
        far_state: tempfile::TempDir,
        far_session: String,
    }

    impl ScratchHost {
        pub fn start(name: &str) -> Option<Self> {
            let hc = find_hc(&std::env::var("PATH").unwrap_or_default())?;
            let local_state = tempfile::Builder::new().prefix("hl").tempdir_in("/tmp").unwrap();
            let local_session = format!("t3-app-{name}-{}", std::process::id());
            let socket = local_state
                .path()
                .join("herdr-core")
                .join(&local_session)
                .join(format!("{local_session}.sock"));
            let started = std::process::Command::new(&hc)
                .args(["server", "start"])
                .env("HC_SESSION", &local_session)
                .env("XDG_STATE_HOME", local_state.path())
                .env_remove("XDG_RUNTIME_DIR")
                .env_remove("HC_SOCKET")
                .output()
                .unwrap();
            assert!(started.status.success(), "{}", String::from_utf8_lossy(&started.stderr));
            let deadline = Instant::now() + Duration::from_secs(10);
            let client = loop {
                match HcClient::connect_socket(&socket) {
                    Ok(client) => break client,
                    Err(error) => assert!(Instant::now() < deadline, "{error}"),
                }
                std::thread::sleep(Duration::from_millis(50));
            };

            let far_state = tempfile::Builder::new().prefix("hf").tempdir_in("/tmp").unwrap();
            let far_session = format!("t3-far-{name}-{}", std::process::id());
            let script = far_state.path().join("link.sh");
            let noted = far_state.path().join("link.pid");
            std::fs::write(
                &script,
                format!(
                    "[ -e {0}.down ] && exit 1\necho $$ > {0}\nunset XDG_RUNTIME_DIR HC_SOCKET HC_SESSION\nXDG_STATE_HOME={1} exec sh -c \"$1\"\n",
                    noted.display(),
                    far_state.path().display(),
                ),
            )
            .unwrap();
            let via = format!("sh {}", script.display());
            let machine = "box".to_owned();
            client.add_machine_via(&via, &machine, Some(&far_session)).unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            while !client.machines().unwrap().iter().any(|m| m.name == machine && m.is_connected())
            {
                assert!(Instant::now() < deadline, "machine never connected");
                std::thread::sleep(Duration::from_millis(50));
            }
            Some(Self { client, machine, _local_state: local_state, far_state, far_session })
        }

        pub fn reachable(&self, reachable: bool) {
            let flag = self.far_state.path().join("link.pid.down");
            if reachable {
                let _ = std::fs::remove_file(flag);
            } else {
                std::fs::write(flag, "").unwrap();
            }
        }

        pub fn cut(&self) {
            if let Ok(noted) = std::fs::read_to_string(self.far_state.path().join("link.pid")) {
                let pid = noted.trim();
                let _ = std::process::Command::new("pkill").args(["-P", pid]).status();
                let _ = std::process::Command::new("kill").arg(pid).status();
            }
        }

        fn far_socket(&self) -> PathBuf {
            self.far_state
                .path()
                .join("herdr-core")
                .join(&self.far_session)
                .join(format!("{}.sock", self.far_session))
        }
    }

    impl Drop for ScratchHost {
        fn drop(&mut self) {
            if let Ok(far) = HcClient::connect_socket(&self.far_socket()) {
                let _ = far.stop_server();
            }
            let _ = self.client.stop_server();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;
    use tempest_core::vcs::git_changes::{ChangeType, GitChanges};

    fn git(dir: &std::path::Path, args: &[&str]) {
        let done = std::process::Command::new("git").args(args).current_dir(dir).output().unwrap();
        assert!(done.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&done.stderr));
    }

    #[test]
    fn remote_fs_and_git_work_over_a_scratch_host() {
        let Some(host) = test_support::ScratchHost::start("hostfs") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().canonicalize().unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.name", "Tester"]);
        git(&repo, &["config", "user.email", "t@example.com"]);
        git(&repo, &["config", "commit.gpgsign", "false"]);
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join(".gitignore"), "*.log\n").unwrap();
        std::fs::write(repo.join("notes.txt"), "one\ntwo\n").unwrap();
        std::fs::write(repo.join("src/lib.rs"), "pub fn f() {}\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "first"]);
        std::fs::write(repo.join("debug.log"), "ignored\n").unwrap();

        let repo_str = repo.to_string_lossy().into_owned();
        let fs = HostFs::new(host.client.clone(), &host.machine);

        // Directory listing marks gitignored files and uses ssh:// paths.
        let entries = fs.list_dir(&repo_str, &repo_str).unwrap();
        let log = entries.iter().find(|e| e.name == "debug.log").unwrap();
        assert!(log.is_ignored);
        assert_eq!(log.full_path, format!("ssh://box{repo_str}/debug.log"));
        assert!(!entries.iter().find(|e| e.name == "notes.txt").unwrap().is_ignored);

        // Create file and directory, refuse duplicates and symlink escapes, delete safely.
        let made = fs.create_file(&repo_str, &repo_str, "fresh.txt").unwrap();
        assert_eq!(made, format!("ssh://box{repo_str}/fresh.txt"));
        assert_eq!(
            fs.create_file(&repo_str, &repo_str, "fresh.txt"),
            Err(FsError::Exists("File already exists"))
        );
        let subdir = fs.create_directory(&repo_str, &repo_str, "extra").unwrap();
        assert_eq!(subdir, format!("ssh://box{repo_str}/extra"));
        // Refusing to delete the worktree root itself.
        assert!(fs.delete_entry(&repo_str, &repo_str).is_err());
        fs.delete_entry(&format!("{repo_str}/extra"), &repo_str).unwrap();
        assert!(!repo.join("extra").exists());

        // Ancestor symlink escape is blocked for both create and delete.
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("keep.txt"), "safe\n").unwrap();
        std::os::unix::fs::symlink(outside.path(), repo.join("escape")).unwrap();
        assert!(fs.create_file(&repo_str, &format!("{repo_str}/escape"), "x.txt").is_err());
        assert!(fs.delete_entry(&format!("{repo_str}/escape/keep.txt"), &repo_str).is_err());
        assert!(outside.path().join("keep.txt").exists());
        // Deleting the symlink itself removes the link and spares the outside dir.
        fs.delete_entry(&format!("{repo_str}/escape"), &repo_str).unwrap();
        assert!(repo.join("escape").symlink_metadata().is_err());
        assert!(outside.path().join("keep.txt").exists());

        // Read, cksum-guarded write (catches same-size same-second edits and missing files).
        let notes = format!("{repo_str}/notes.txt");
        let (text, stamp1) = fs.read_file(&notes).unwrap();
        assert_eq!(text, "one\ntwo\n");
        let stamp2 = fs.write_file_checked(&notes, b"one\nTWO\n", Some(&stamp1.cksum)).unwrap();
        assert_ne!(stamp1.cksum, stamp2.cksum);
        // Same-size edit on the host in the same second is caught by cksum.
        std::fs::write(repo.join("notes.txt"), "ONE\ntwo\n").unwrap();
        assert_eq!(
            fs.write_file_checked(&notes, b"clobber\n", Some(&stamp2.cksum)),
            Err(RemoteWriteError::ChangedOnDisk)
        );
        assert_eq!(std::fs::read_to_string(repo.join("notes.txt")).unwrap(), "ONE\ntwo\n");
        // Forced save after acknowledging conflict succeeds.
        let _stamp3 = fs.write_file_checked(&notes, b"one\nTWO\n", None).unwrap();
        assert_eq!(fs.committed_content(&notes).as_deref(), Some("one\ntwo\n"));
        assert_eq!(fs.committed_content(&format!("{repo_str}/fresh.txt")).as_deref(), Some(""));

        // Read-only file is refused.
        std::fs::set_permissions(repo.join("fresh.txt"), std::fs::Permissions::from_mode(0o444))
            .unwrap();
        assert_eq!(
            fs.write_file_checked(&format!("{repo_str}/fresh.txt"), b"x", None),
            Err(RemoteWriteError::PermissionDenied)
        );
        std::fs::set_permissions(repo.join("fresh.txt"), std::fs::Permissions::from_mode(0o644))
            .unwrap();

        // Go to File listing respects gitignore.
        let listed = fs.list_files(&repo_str);
        assert!(
            listed.contains(&"notes.txt".to_owned()) && listed.contains(&"src/lib.rs".to_owned())
        );
        assert!(!listed.contains(&"debug.log".to_owned()));

        // RemoteGit refuses a folder below the repository root (prevents acting on wrong paths).
        let sub_git = RemoteGit::new(host.client.clone(), &host.machine, format!("{repo_str}/src"));
        assert!(
            GitChanges::on_host(&sub_git)
                .status()
                .unwrap_err()
                .0
                .contains("Add the repository root folder")
        );

        // RemoteGit at repo root: status, diff, stage, commit, revert.
        let remote_git = RemoteGit::new(host.client.clone(), &host.machine, &repo_str);
        let changes = GitChanges::on_host(&remote_git);
        let status = changes.status().unwrap();
        assert_eq!(status.branch, "main");
        assert!(status.files.iter().any(|f| {
            f.path == "notes.txt" && f.change_type == ChangeType::Modified && !f.staged
        }));
        assert!(
            status
                .files
                .iter()
                .any(|f| f.path == "fresh.txt" && f.change_type == ChangeType::Untracked)
        );

        let diff = changes.file_diff("notes.txt", false);
        assert_eq!(
            (diff.original_content.as_str(), diff.modified_content.as_str()),
            ("one\ntwo\n", "one\nTWO\n")
        );

        changes.stage(&["notes.txt".into()]).unwrap();
        let hash = changes.commit("update notes", false).unwrap();
        assert!(hash.is_some());
        let (commits, _) = changes.recent_commits(5).unwrap();
        assert_eq!(commits[0].message, "update notes");

        // Revert untracked file removes it on the host.
        changes.revert(&["fresh.txt".into()]).unwrap();
        assert!(!repo.join("fresh.txt").exists());
        assert!(changes.status().unwrap().files.is_empty());
    }
}
