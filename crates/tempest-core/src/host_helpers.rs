//! Installing and checking Tempest's host helper binaries (`tempest` and
//! `tempest-hook`) on SSH hosts.
//!
//! Nothing here connects to a host directly and nothing depends on GPUI.
//! The caller runs the POSIX scripts over herdr-core (`machine.exec`) and
//! feeds the results back to the parsers here.
//!
//! Where binaries come from, in order:
//! 1. `TEMPEST_HOST_HELPERS_DIR` (override directory for development and tests).
//! 2. This Tempest installation's own `tempest` and `tempest-hook`, when the
//!    host has the same OS and architecture as this Mac.
//! 3. Bundled helpers under `Contents/Resources/host-helpers/<target>/`, if
//!    present.
//! 4. A previously verified download in the local cache for `<version>/<target>`.
//! 5. GitHub release `v<version>` (`tempest-helpers-<target>.tar.gz`), with its
//!    SHA-256 checked against `SHA256SUMS` (or the asset's GitHub digest).
//!
//! Nothing is ever downloaded or copied to a host until the user agrees.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::Value;

use crate::host_os::HostOs;
use crate::process::run_with_timeout;
use crate::update::{self, CHECKSUMS, REPOSITORY, Version, checksum_for, sha256_file};

/// Relative directory under `$HOME` where Tempest keeps its host files:
/// binaries (`bin/`), injected hook/MCP configs (`runtime/`), shown pages
/// (`mcp-pages/`) and agent inboxes (`inbox/`).
pub const REMOTE_DATA_REL: &str = ".local/share/tempest";
pub const REMOTE_BIN_REL: &str = ".local/share/tempest/bin";
pub const REMOTE_RUNTIME_REL: &str = ".local/share/tempest/runtime";
pub const REMOTE_MCP_PAGES_REL: &str = ".local/share/tempest/mcp-pages";
pub const REMOTE_MESSAGES_REL: &str = ".local/share/tempest/messages";

/// Override directory holding `<target>/{tempest,tempest-hook}` or
/// `tempest-helpers-<target>.tar.gz` for local development and tests.
pub const HELPERS_DIR_ENV: &str = "TEMPEST_HOST_HELPERS_DIR";

/// Override URL for the release JSON used to download host helpers
/// (`https://` or `file://`), for tests.
pub const HELPERS_FEED_ENV: &str = "TEMPEST_HOST_HELPERS_FEED";

/// Chunk size (raw bytes) for uploading helper binaries via `machine.exec`.
/// Stays comfortably below herdr-core's 8 MiB stdin limit even after base64.
pub const UPLOAD_CHUNK_BYTES: usize = 1024 * 1024;

const CHECK_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const TOOL_TIMEOUT: Duration = Duration::from_secs(60);

/// A supported OS + CPU architecture for remote host helper binaries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HostTarget {
    LinuxX86_64,
    LinuxAarch64,
    DarwinAarch64,
    DarwinX86_64,
}

impl HostTarget {
    /// Classify `uname -s` and `uname -m` into a supported target.
    pub fn from_uname(os: &str, arch: &str) -> Option<Self> {
        match (os.trim(), arch.trim()) {
            ("Linux", "x86_64" | "amd64") => Some(Self::LinuxX86_64),
            ("Linux", "aarch64" | "arm64") => Some(Self::LinuxAarch64),
            ("Darwin", "arm64" | "aarch64") => Some(Self::DarwinAarch64),
            ("Darwin", "x86_64") => Some(Self::DarwinX86_64),
            _ => None,
        }
    }

    /// The target this binary was compiled for.
    pub fn local() -> Option<Self> {
        match (std::env::consts::OS, std::env::consts::ARCH) {
            ("linux", "x86_64") => Some(Self::LinuxX86_64),
            ("linux", "aarch64") => Some(Self::LinuxAarch64),
            ("macos", "aarch64") => Some(Self::DarwinAarch64),
            ("macos", "x86_64") => Some(Self::DarwinX86_64),
            _ => None,
        }
    }

    pub fn os(self) -> HostOs {
        match self {
            Self::LinuxX86_64 | Self::LinuxAarch64 => HostOs::Linux,
            Self::DarwinAarch64 | Self::DarwinX86_64 => HostOs::MacOs,
        }
    }

    /// Short identifier used in release asset names and cache directories.
    pub fn id(self) -> &'static str {
        match self {
            Self::LinuxX86_64 => "linux-x86_64",
            Self::LinuxAarch64 => "linux-aarch64",
            Self::DarwinAarch64 => "darwin-aarch64",
            Self::DarwinX86_64 => "darwin-x86_64",
        }
    }

    /// Rust target triple built in CI for this host platform.
    pub fn rust_target(self) -> &'static str {
        match self {
            Self::LinuxX86_64 => "x86_64-unknown-linux-musl",
            Self::LinuxAarch64 => "aarch64-unknown-linux-musl",
            Self::DarwinAarch64 => "aarch64-apple-darwin",
            Self::DarwinX86_64 => "x86_64-apple-darwin",
        }
    }

    /// Human-readable label for dialogs and settings.
    pub fn display_name(self) -> &'static str {
        match self {
            Self::LinuxX86_64 => "Linux (x86_64)",
            Self::LinuxAarch64 => "Linux (arm64)",
            Self::DarwinAarch64 => "macOS (Apple Silicon)",
            Self::DarwinX86_64 => "macOS (Intel)",
        }
    }

    /// Release tarball name published alongside `Tempest.dmg` and `SHA256SUMS`.
    pub fn asset_name(self) -> String {
        format!("tempest-helpers-{}.tar.gz", self.id())
    }
}

impl fmt::Display for HostTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

/// Validated remote helper directories rooted under a host's `$HOME`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostHelperPaths {
    home: String,
}

impl HostHelperPaths {
    pub fn from_home(home: &str) -> Option<Self> {
        let trimmed = home.trim_end_matches('/');
        if !home.starts_with('/') || home.chars().any(char::is_control) {
            return None;
        }
        let normalized = if trimmed.is_empty() { "/".to_owned() } else { trimmed.to_owned() };
        Some(Self { home: normalized })
    }

    pub fn home(&self) -> &str {
        &self.home
    }

    fn join(&self, rel: &str) -> String {
        if self.home == "/" { format!("/{rel}") } else { format!("{}/{rel}", self.home) }
    }

    pub fn data_dir(&self) -> String {
        self.join(REMOTE_DATA_REL)
    }

    pub fn bin_dir(&self) -> String {
        self.join(REMOTE_BIN_REL)
    }

    pub fn tempest(&self) -> String {
        format!("{}/tempest", self.bin_dir())
    }

    pub fn tempest_hook(&self) -> String {
        format!("{}/tempest-hook", self.bin_dir())
    }

    pub fn runtime_dir(&self) -> String {
        self.join(REMOTE_RUNTIME_REL)
    }

    pub fn mcp_pages_dir(&self) -> String {
        self.join(REMOTE_MCP_PAGES_REL)
    }

    /// Path to a page written by `tempest mcp` on the host, rejecting anything
    /// that is not a strict UUID.
    pub fn mcp_page_file(&self, uuid: &str) -> Option<String> {
        is_strict_uuid(uuid).then(|| format!("{}/{uuid}.html", self.mcp_pages_dir()))
    }
}

/// Outcome of probing a connected host for `tempest` and `tempest-hook`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostHelpersStatus {
    /// Both binaries exist and match the app's version.
    Ready { target: HostTarget, home: String, version: String },
    /// One or both binaries are missing (or not executable).
    Missing { target: HostTarget, home: String },
    /// Binaries are installed, but at least one version does not match the app.
    VersionMismatch {
        target: HostTarget,
        home: String,
        installed_tempest: Option<String>,
        installed_hook: Option<String>,
        expected: String,
    },
    /// Host OS or architecture has no prebuilt helper binaries.
    Unsupported { os: String, arch: String, home: String },
}

impl HostHelpersStatus {
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }

    pub fn home(&self) -> &str {
        match self {
            Self::Ready { home, .. }
            | Self::Missing { home, .. }
            | Self::VersionMismatch { home, .. }
            | Self::Unsupported { home, .. } => home,
        }
    }

    pub fn target(&self) -> Option<HostTarget> {
        match self {
            Self::Ready { target, .. }
            | Self::Missing { target, .. }
            | Self::VersionMismatch { target, .. } => Some(*target),
            Self::Unsupported { .. } => None,
        }
    }

    /// What the host runs, whether or not there are helpers for it.
    pub fn os(&self) -> Option<HostOs> {
        match self {
            Self::Unsupported { os, .. } => HostOs::from_uname(os),
            _ => self.target().map(HostTarget::os),
        }
    }

    pub fn helper_paths(&self) -> Option<HostHelperPaths> {
        HostHelperPaths::from_home(self.home())
    }

    /// Short description of the installed version for a mismatch notice.
    pub fn installed_summary(&self) -> Option<String> {
        match self {
            Self::VersionMismatch { installed_tempest, installed_hook, .. } => {
                match (installed_tempest.as_deref(), installed_hook.as_deref()) {
                    (Some(a), Some(b)) if a == b => Some(a.to_owned()),
                    (Some(a), Some(b)) => Some(format!("tempest {a}, tempest-hook {b}")),
                    (Some(a), None) => Some(format!("tempest {a} (tempest-hook missing)")),
                    (None, Some(b)) => Some(format!("tempest-hook {b} (tempest missing)")),
                    (None, None) => None,
                }
            }
            Self::Ready { version, .. } => Some(version.clone()),
            _ => None,
        }
    }
}

/// Read-only POSIX `/bin/sh` probe that prints five lines:
/// 1. `uname -s`
/// 2. `uname -m`
/// 3. `$HOME`
/// 4. first line of `$HOME/.local/share/tempest/bin/tempest --version` (or empty)
/// 5. first line of `$HOME/.local/share/tempest/bin/tempest-hook --version` (or empty)
pub const PROBE_HOST_HELPERS_SCRIPT: &str = "\
os=$(uname -s 2>/dev/null || true)
arch=$(uname -m 2>/dev/null || true)
home=${HOME:-}
bin=\"$home/.local/share/tempest/bin\"
tv=''
if [ -x \"$bin/tempest\" ]; then
  tv=$(\"$bin/tempest\" --version 2>/dev/null | head -n 1 || true)
fi
hv=''
if [ -x \"$bin/tempest-hook\" ]; then
  hv=$(\"$bin/tempest-hook\" --version 2>/dev/null | head -n 1 || true)
fi
printf '%s\\n%s\\n%s\\n%s\\n%s\\n' \"$os\" \"$arch\" \"$home\" \"$tv\" \"$hv\"";

/// Extract the version token from `tempest <ver> (...)` or `tempest-hook <ver>`.
pub fn parse_binary_version(line: &str, expected_program: &str) -> Option<String> {
    let mut words = line.split_whitespace();
    let program = words.next()?;
    if program != expected_program {
        return None;
    }
    let version = words.next()?;
    Version::parse(version).map(|v| v.to_string())
}

/// Normalize a Tempest version string the same way [`parse_binary_version`]
/// does (stripping an optional `v` prefix and `+build` metadata when valid).
pub fn normalize_version(version: &str) -> String {
    Version::parse(version).map(|v| v.to_string()).unwrap_or_else(|| version.to_owned())
}

/// Parse the output of [`PROBE_HOST_HELPERS_SCRIPT`].
pub fn parse_probe_output(
    stdout: &str,
    expected_version: &str,
) -> Result<HostHelpersStatus, String> {
    let mut lines = stdout.split('\n');
    let os = lines.next().unwrap_or_default().trim().to_owned();
    let arch = lines.next().unwrap_or_default().trim().to_owned();
    let home = lines.next().unwrap_or_default().trim().to_owned();
    let tempest_line = lines.next().unwrap_or_default().trim();
    let hook_line = lines.next().unwrap_or_default().trim();

    if os.is_empty() || arch.is_empty() || HostHelperPaths::from_home(&home).is_none() {
        return Err("Host probe returned incomplete platform information".to_owned());
    }
    let Some(target) = HostTarget::from_uname(&os, &arch) else {
        return Ok(HostHelpersStatus::Unsupported { os, arch, home });
    };
    let installed_tempest = parse_binary_version(tempest_line, "tempest");
    let installed_hook = parse_binary_version(hook_line, "tempest-hook");
    let expected = normalize_version(expected_version);

    match (&installed_tempest, &installed_hook) {
        (Some(t), Some(h)) if t == &expected && h == &expected => {
            Ok(HostHelpersStatus::Ready { target, home, version: expected })
        }
        (None, None) => Ok(HostHelpersStatus::Missing { target, home }),
        _ => Ok(HostHelpersStatus::VersionMismatch {
            target,
            home,
            installed_tempest,
            installed_hook,
            expected,
        }),
    }
}

/// Validate a staging token (non-empty hex/hyphen, <= 64 chars) and derive the
/// exact staging directory path locally so the client never trusts an arbitrary
/// path echoed by a remote host.
pub fn expected_helper_stage_dir(bin_dir: &str, token: &str) -> Option<String> {
    if !bin_dir.starts_with('/') || bin_dir.chars().any(char::is_control) {
        return None;
    }
    if token.is_empty()
        || token.len() > 64
        || !token.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
    {
        return None;
    }
    let trimmed = bin_dir.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    Some(format!("{trimmed}/.staging-{token}"))
}

/// POSIX `/bin/sh` script (`$1` = data_dir, `$2` = bin_dir, `$3` = staging_token)
/// that ensures `$1` exists with mode `0700`, `$2` exists (neither a symlink),
/// and atomically creates a fresh private staging directory `$2/.staging-$3`.
pub const HELPER_STAGE_INIT_SCRIPT: &str = "\
set -eu
data=$1 bin=$2 token=$3
case \"$data\" in /*) ;; *) exit 22;; esac
case \"$bin\" in /*) ;; *) exit 22;; esac
case \"$token\" in ''|*[!0-9a-fA-F-]*) exit 22;; esac
[ ! -L \"$data\" ] || exit 18
[ ! -L \"$bin\" ] || exit 18
mkdir -p -- \"$data\" \"$bin\"
chmod 700 \"$data\"
stage=\"${bin%/}/.staging-$token\"
(umask 077 && mkdir -- \"$stage\" && : > \"$stage/tempest\" && : > \"$stage/tempest-hook\")
printf '%s\\n' \"$stage\"";

/// POSIX `/bin/sh` script (`$1` = bin_dir, `$2` = staging_token, `$3` = filename)
/// that appends stdin to `$1/.staging-$2/$3` after verifying no symlink.
pub const HELPER_STAGE_APPEND_SCRIPT: &str = "\
set -eu
bin=$1 token=$2 name=$3
case \"$bin\" in /*) ;; *) exit 22;; esac
case \"$token\" in ''|*[!0-9a-fA-F-]*) exit 22;; esac
case \"$name\" in tempest|tempest-hook) ;; *) exit 22;; esac
stage=\"${bin%/}/.staging-$token\"
[ -d \"$stage\" ] && [ ! -L \"$stage\" ] || exit 18
[ -f \"$stage/$name\" ] && [ ! -L \"$stage/$name\" ] || exit 18
cat >> \"$stage/$name\"";

/// POSIX `/bin/sh` script that verifies integrity (SHA-256 when available, else
/// POSIX `cksum`), validates `--version` on both staged binaries *before*
/// modifying `$1`, swaps both into `$1` with rollback if the second move fails,
/// removes the staging directory, and prints both `--version` lines.
///
/// Args: `$1` = bin_dir, `$2` = staging_token, `$3` = expected_version,
///       `$4` = tempest sha256, `$5` = tempest cksum,
///       `$6` = hook sha256, `$7` = hook cksum.
pub const HELPER_STAGE_COMMIT_SCRIPT: &str = r#"set -eu
bin=$1 token=$2 expected_ver=$3 t_sha=$4 t_ck=$5 h_sha=$6 h_ck=$7
case "$bin" in /*) ;; *) exit 22;; esac
case "$token" in ''|*[!0-9a-fA-F-]*) exit 22;; esac
[ -n "$expected_ver" ] || exit 22
stage="${bin%/}/.staging-$token"
[ -d "$stage" ] && [ ! -L "$stage" ] || exit 18
verify() {
  file=$1 want_sha=$2 want_ck=$3
  if command -v sha256sum >/dev/null 2>&1; then
    got=$(sha256sum "$file" | awk '{print $1}')
    [ "$got" = "$want_sha" ] || { echo "sha256 mismatch for $file: $got != $want_sha" >&2; exit 41; }
  elif command -v shasum >/dev/null 2>&1; then
    got=$(shasum -a 256 "$file" | awk '{print $1}')
    [ "$got" = "$want_sha" ] || { echo "sha256 mismatch for $file: $got != $want_sha" >&2; exit 41; }
  elif command -v openssl >/dev/null 2>&1; then
    got=$(openssl dgst -sha256 "$file" | awk '{print $NF}')
    [ "$got" = "$want_sha" ] || { echo "sha256 mismatch for $file: $got != $want_sha" >&2; exit 41; }
  else
    got=$(cksum < "$file" | awk '{print $1 " " $2}')
    [ "$got" = "$want_ck" ] || { echo "cksum mismatch for $file: $got != $want_ck" >&2; exit 41; }
  fi
}
verify "$stage/tempest" "$t_sha" "$t_ck"
verify "$stage/tempest-hook" "$h_sha" "$h_ck"
chmod 755 "$stage/tempest" "$stage/tempest-hook"
t_ver=$("$stage/tempest" --version 2>/dev/null | head -n 1) || { echo "staged tempest failed --version" >&2; exit 42; }
h_ver=$("$stage/tempest-hook" --version 2>/dev/null | head -n 1) || { echo "staged tempest-hook failed --version" >&2; exit 42; }
t_pair=$(printf '%s\n' "$t_ver" | awk '{print $1 " " $2}')
h_pair=$(printf '%s\n' "$h_ver" | awk '{print $1 " " $2}')
[ "$t_pair" = "tempest $expected_ver" ] || { echo "staged tempest version mismatch: $t_ver != tempest $expected_ver" >&2; exit 42; }
[ "$h_pair" = "tempest-hook $expected_ver" ] || { echo "staged tempest-hook version mismatch: $h_ver != tempest-hook $expected_ver" >&2; exit 42; }
had_tempest=0
lock="${bin%/}/.install.lock"
owns_lock=0
interrupted=0
release_lock() {
  trap '' INT TERM
  if [ "$owns_lock" -eq 1 ]; then
    owns_lock=0
    rmdir "$lock" 2>/dev/null || true
  fi
}
# Install EXIT/INT/TERM traps before acquiring the lock so a signal during the
# wait loop cannot terminate the shell while an in-flight mkdir child is still
# running (which would orphan mkdir to create a stale lock later), nor kill the
# shell between mkdir succeeding and the EXIT trap being registered.
trap 'trap "" INT TERM; release_lock' EXIT
trap 'interrupted=130' INT
trap 'interrupted=143' TERM
tries=0
while [ "$tries" -lt 50 ]; do
  [ "$interrupted" -eq 0 ] || exit "$interrupted"
  # Ignore INT/TERM inside the mkdir child so a process-group signal cannot
  # kill mkdir between creating the directory and exiting 0, while the parent
  # shell still catches the signal, waits for mkdir, records owns_lock=1 if it
  # succeeded, and then lets the EXIT trap remove the lock cleanly.
  if (trap '' INT TERM; exec mkdir "$lock") 2>/dev/null; then
    owns_lock=1
    break
  fi
  [ "$interrupted" -eq 0 ] || exit "$interrupted"
  tries=$((tries + 1))
  sleep 0.1 2>/dev/null || { [ "$interrupted" -eq 0 ] || exit "$interrupted"; sleep 1 2>/dev/null || true; }
done
if [ "$owns_lock" -ne 1 ]; then
  [ "$interrupted" -eq 0 ] || exit "$interrupted"
  echo "another helper installation is in progress in $bin" >&2
  exit 43
fi
trap 'exit 130' INT
trap 'exit 143' TERM
[ "$interrupted" -eq 0 ] || exit "$interrupted"
if [ -d "$bin/tempest" ]; then
  echo "cannot overwrite directory at $bin/tempest" >&2
  exit 1
fi
# Defer INT/TERM across the backup + two-move + rollback critical section so
# a signal can never release the lock while publication is half-complete or
# resume unlocked after a trap handler returns.
trap '' INT TERM
if [ -e "$bin/tempest" ] || [ -L "$bin/tempest" ]; then
  cp -pP "$bin/tempest" "$stage/prev-tempest"
  had_tempest=1
fi
mv -f -- "$stage/tempest" "$bin/tempest"
if [ -d "$bin/tempest-hook" ] || ! mv -f -- "$stage/tempest-hook" "$bin/tempest-hook"; then
  if [ "$had_tempest" -eq 1 ]; then
    if ! mv -f -- "$stage/prev-tempest" "$bin/tempest"; then
      echo "failed installing tempest-hook and rollback failed; backup preserved at $stage/prev-tempest" >&2
      exit 44
    fi
  else
    rm -f -- "$bin/tempest" 2>/dev/null || true
  fi
  echo "failed installing tempest-hook; rolled back tempest" >&2
  exit 1
fi
rm -rf -- "$stage"
release_lock
trap - EXIT INT TERM
printf '%s\n%s\n' "$t_ver" "$h_ver"
"#;

/// POSIX `/bin/sh` script (`$1` = bin_dir, `$2` = staging_token) to clean up
/// only the exact staging child `$1/.staging-$2` derived from validated inputs.
pub const HELPER_STAGE_CLEANUP_SCRIPT: &str = "\
set -eu
bin=$1 token=$2
case \"$bin\" in /*) ;; *) exit 22;; esac
case \"$token\" in ''|*[!0-9a-fA-F-]*) exit 22;; esac
stage=\"${bin%/}/.staging-$token\"
[ ! -L \"$stage\" ] || exit 18
rm -rf -- \"$stage\"";

/// POSIX `/bin/sh` script (`$1` = home, `$2` = strict uuid) that reads
/// `$1/.local/share/tempest/mcp-pages/$2.html` without following symlinks,
/// blocking on FIFOs, or suffering check/open races: prefers the installed
/// `tempest read-remote-page` helper (`openat(O_NOFOLLOW | O_NONBLOCK)` +
/// `fstat` + bounded read on the same fd), falling back to Python 3
/// `os.open(..., dir_fd=..., O_NOFOLLOW | O_NONBLOCK)`. Refuses with exit 45
/// if neither safe descriptor-based reader is available.
pub const REMOTE_READ_MCP_PAGE_SCRIPT: &str = r#"set -eu
home=$1 id=$2
case "$home" in /*) ;; *) exit 22;; esac
case "$id" in
  ????????-????-????-????-????????????) ;;
  *) exit 22;;
esac
case "$id" in *[!0-9a-fA-F-]*) exit 22;; esac
base="${home%/}"
helper="$base/.local/share/tempest/bin/tempest"
if [ -x "$helper" ] && [ ! -L "$helper" ]; then
  if [ "$("$helper" read-remote-page --probe 2>/dev/null || true)" = "TEMPEST_READ_PAGE_V1" ]; then
    exec "$helper" read-remote-page "$id"
  fi
fi
if command -v python3 >/dev/null 2>&1; then
  exec python3 -c '
import errno, os, stat, sys
home, uuid = sys.argv[1], sys.argv[2]
limit = 8 * 1024 * 1024
dir_flags = os.O_RDONLY | getattr(os, "O_DIRECTORY", 0) | getattr(os, "O_NOFOLLOW", 0)
file_flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)
fd = None
try:
    cur = os.open(home, os.O_RDONLY | getattr(os, "O_DIRECTORY", 0))
    for part in (".local", "share", "tempest", "mcp-pages"):
        nxt = os.open(part, dir_flags, dir_fd=cur)
        os.close(cur)
        cur = nxt
    fd = os.open(f"{uuid}.html", file_flags, dir_fd=cur)
    os.close(cur)
    st = os.fstat(fd)
    if not stat.S_ISREG(st.st_mode):
        sys.exit(18)
    if st.st_size > limit:
        sys.stderr.write("remote page exceeds 8 MiB limit\n")
        sys.exit(27)
    data = bytearray()
    while len(data) <= limit:
        chunk = os.read(fd, min(65536, limit + 1 - len(data)))
        if not chunk:
            break
        data.extend(chunk)
    if len(data) > limit:
        sys.stderr.write("remote page exceeds 8 MiB limit\n")
        sys.exit(27)
    sys.stdout.buffer.write(data)
except OSError as e:
    if e.errno in (errno.ELOOP, errno.ENOTDIR):
        sys.exit(18)
    if e.errno == errno.ENOENT:
        sys.exit(2)
    sys.stderr.write(f"{e}\n")
    sys.exit(1)
finally:
    if fd is not None:
        os.close(fd)
' "$base" "$id"
fi
echo "no safe no-follow remote page reader available on host" >&2
exit 45
"#;

/// Where a pair of helper binaries came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelperSourceKind {
    OverrideDir,
    LocalApp,
    Bundled,
    Cache,
    GitHubRelease,
}

/// Verified helper binaries on this Mac, ready to upload to a host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedHelpers {
    pub tempest: PathBuf,
    pub tempest_hook: PathBuf,
    pub source: HelperSourceKind,
}

/// Where cached helper downloads live on this Mac.
pub fn helpers_cache_dir(paths: &crate::config::Paths) -> PathBuf {
    paths.root().join("host-helpers")
}

/// Describe where helpers will come from *before* downloading anything, so the
/// consent dialog can tell the user truthfully what will happen.
pub fn describe_install_source(
    target: HostTarget,
    version: &str,
    local_bin_dir: Option<&Path>,
    cache_dir: &Path,
) -> String {
    if let Some(dir) = std::env::var_os(HELPERS_DIR_ENV).filter(|v| !v.is_empty()) {
        return format!("loaded from local override directory ({})", Path::new(&dir).display());
    }
    if HostTarget::local() == Some(target)
        && local_bin_dir
            .is_some_and(|dir| dir.join("tempest").is_file() && dir.join("tempest-hook").is_file())
    {
        return "copied directly from this Tempest app".to_owned();
    }
    if let Some(dir) = local_bin_dir.and_then(bundled_helpers_dir)
        && dir.join(target.id()).join("tempest").is_file()
        && dir.join(target.id()).join("tempest-hook").is_file()
    {
        return "copied from this Tempest bundle".to_owned();
    }
    if cached_helpers_valid(&cache_dir.join(version).join(target.id())).is_some() {
        return format!("copied from local verified cache for v{version}");
    }
    format!(
        "downloaded from GitHub release v{version} ({}) with SHA-256 verified",
        target.asset_name()
    )
}

fn bundled_helpers_dir(local_bin_dir: &Path) -> Option<PathBuf> {
    let contents = local_bin_dir.parent()?;
    if local_bin_dir.file_name()? == "MacOS" && contents.file_name()? == "Contents" {
        Some(contents.join("Resources/host-helpers"))
    } else {
        None
    }
}

fn cached_helpers_valid(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let tempest = dir.join("tempest");
    let hook = dir.join("tempest-hook");
    let manifest = std::fs::read_to_string(dir.join("SHA256")).ok()?;
    let want_t = checksum_for(&manifest, "tempest")?;
    let want_h = checksum_for(&manifest, "tempest-hook")?;
    if !tempest.is_file() || !hook.is_file() {
        return None;
    }
    if sha256_file(&tempest).ok().as_deref() != Some(want_t.as_str()) {
        return None;
    }
    if sha256_file(&hook).ok().as_deref() != Some(want_h.as_str()) {
        return None;
    }
    Some((tempest, hook))
}

fn write_cache_manifest(dir: &Path, tempest: &Path, hook: &Path) -> Result<(), String> {
    let t_sha = sha256_file(tempest).map_err(|e| format!("could not hash tempest: {e}"))?;
    let h_sha = sha256_file(hook).map_err(|e| format!("could not hash tempest-hook: {e}"))?;
    std::fs::write(dir.join("SHA256"), format!("{t_sha}  tempest\n{h_sha}  tempest-hook\n"))
        .map_err(|e| format!("could not write helper cache manifest: {e}"))
}

fn cache_lock(dest: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let table = LOCKS.get_or_init(Default::default);
    let mut map = table.lock().unwrap_or_else(|e| e.into_inner());
    map.entry(dest.to_path_buf()).or_insert_with(|| Arc::new(Mutex::new(()))).clone()
}

/// Obtain verified helper binaries for `target` and `version` on this Mac.
/// May download from GitHub when no local copy or verified cache is available;
/// call off the main thread, and only after the user has agreed.
pub fn resolve_helper_binaries(
    target: HostTarget,
    version: &str,
    local_bin_dir: Option<&Path>,
    cache_dir: &Path,
) -> Result<ResolvedHelpers, String> {
    // 1. Explicit override directory (for development and tests).
    if let Some(raw) = std::env::var_os(HELPERS_DIR_ENV).filter(|v| !v.is_empty()) {
        let base = PathBuf::from(raw);
        let sub = base.join(target.id());
        if sub.join("tempest").is_file() && sub.join("tempest-hook").is_file() {
            return Ok(ResolvedHelpers {
                tempest: sub.join("tempest"),
                tempest_hook: sub.join("tempest-hook"),
                source: HelperSourceKind::OverrideDir,
            });
        }
        let tarball = base.join(target.asset_name());
        if tarball.is_file() {
            let digest = sha256_file(&tarball).map_err(|e| {
                format!("could not hash override archive {}: {e}", tarball.display())
            })?;
            let dest =
                cache_dir.join(format!("{version}-override-{}", &digest[..16])).join(target.id());
            let (tempest, tempest_hook) = unpack_helpers_tarball(&tarball, &dest)?;
            return Ok(ResolvedHelpers {
                tempest,
                tempest_hook,
                source: HelperSourceKind::OverrideDir,
            });
        }
        return Err(format!(
            "{HELPERS_DIR_ENV} ({}) has no helpers for {}",
            base.display(),
            target.id()
        ));
    }

    // 2. Same-platform local binaries beside tempest-app.
    if HostTarget::local() == Some(target)
        && let Some(dir) = local_bin_dir
    {
        let tempest = dir.join("tempest");
        let tempest_hook = dir.join("tempest-hook");
        if tempest.is_file() && tempest_hook.is_file() {
            return Ok(ResolvedHelpers {
                tempest,
                tempest_hook,
                source: HelperSourceKind::LocalApp,
            });
        }
    }

    // 3. Bundled helpers inside the .app Resources directory, if present.
    if let Some(dir) = local_bin_dir.and_then(bundled_helpers_dir) {
        let sub = dir.join(target.id());
        if sub.join("tempest").is_file() && sub.join("tempest-hook").is_file() {
            return Ok(ResolvedHelpers {
                tempest: sub.join("tempest"),
                tempest_hook: sub.join("tempest-hook"),
                source: HelperSourceKind::Bundled,
            });
        }
    }

    // 4 & 5. Verified local cache or SHA-256-checked GitHub release download,
    // serialized per cache destination so concurrent installs for two hosts of
    // the same target share one verified publication and never delete each
    // other's staging or active cache files.
    let cached_dir = cache_dir.join(version).join(target.id());
    let lock = cache_lock(&cached_dir);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((tempest, tempest_hook)) = cached_helpers_valid(&cached_dir) {
        return Ok(ResolvedHelpers { tempest, tempest_hook, source: HelperSourceKind::Cache });
    }
    let feed = std::env::var(HELPERS_FEED_ENV).unwrap_or_else(|_| {
        format!("https://api.github.com/repos/{REPOSITORY}/releases/tags/v{version}")
    });
    download_release_helpers_locked(&feed, target, version, &cached_dir)
}

fn run_tool(command: &[&str], timeout: Duration) -> Result<crate::process::Ran, String> {
    let owned: Vec<String> = command.iter().map(|s| (*s).to_owned()).collect();
    let ran = run_with_timeout(&owned, None, None, None, timeout)
        .ok_or_else(|| format!("{} could not be started", command[0]))?;
    if ran.timed_out {
        return Err(format!("{} took too long", command[0]));
    }
    Ok(ran)
}

fn last_line(ran: &crate::process::Ran) -> String {
    let said = if ran.stderr.trim().is_empty() { &ran.stdout } else { &ran.stderr };
    said.lines().rev().find(|line| !line.trim().is_empty()).unwrap_or_default().trim().to_owned()
}

fn curl_fetch(address: &str, to: Option<&Path>, timeout: Duration) -> Result<String, String> {
    let mut command = vec![
        "/usr/bin/curl",
        "--fail-with-body",
        "--silent",
        "--show-error",
        "--location",
        "--proto",
        "=https,file",
        "--max-time",
    ];
    let seconds = timeout.as_secs().to_string();
    command.push(&seconds);
    command.extend(["-H", "Accept: application/vnd.github+json", "-A", "Tempest-HostHelpers"]);
    let output;
    if let Some(to) = to {
        output = to.to_string_lossy().into_owned();
        command.extend(["-o", &output]);
    }
    command.push(address);
    let ran = run_tool(&command, timeout + Duration::from_secs(5))?;
    if ran.exit_code != Some(0) {
        let said = serde_json::from_str::<Value>(&ran.stdout)
            .ok()
            .and_then(|body| body.get("message").and_then(Value::as_str).map(str::to_owned));
        return Err(match said {
            Some(message) => format!("GitHub said: {message}"),
            None => format!("could not fetch {address}: {}", last_line(&ran)),
        });
    }
    Ok(ran.stdout)
}

/// Download `tempest-helpers-<target>.tar.gz` from `feed_url`, check its
/// SHA-256 against `SHA256SUMS` (or the asset digest), and unpack into `dest`.
pub fn download_release_helpers(
    feed_url: &str,
    target: HostTarget,
    expected_version: &str,
    dest: &Path,
) -> Result<ResolvedHelpers, String> {
    let lock = cache_lock(dest);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((tempest, tempest_hook)) = cached_helpers_valid(dest) {
        return Ok(ResolvedHelpers { tempest, tempest_hook, source: HelperSourceKind::Cache });
    }
    download_release_helpers_locked(feed_url, target, expected_version, dest)
}

fn download_release_helpers_locked(
    feed_url: &str,
    target: HostTarget,
    expected_version: &str,
    dest: &Path,
) -> Result<ResolvedHelpers, String> {
    let release_json = curl_fetch(feed_url, None, CHECK_TIMEOUT)?;
    let release = update::parse_release(&release_json)?;
    if let Some(want) = Version::parse(expected_version)
        && release.version != want
    {
        return Err(format!(
            "Release {} is version {}, not {expected_version}",
            release.tag, release.version
        ));
    }
    let asset_name = target.asset_name();
    let asset = release.asset(&asset_name).ok_or_else(|| {
        format!(
            "Release {} does not publish helper binaries for {} ({asset_name})",
            release.tag,
            target.display_name()
        )
    })?;
    let expected_sha256 = match release.asset(CHECKSUMS) {
        Some(sums) => checksum_for(&curl_fetch(&sums.url, None, CHECK_TIMEOUT)?, &asset_name)
            .ok_or_else(|| format!("{CHECKSUMS} of {} does not list {asset_name}", release.tag))?,
        None => asset
            .sha256
            .clone()
            .ok_or_else(|| format!("{} publishes no SHA-256 for {asset_name}", release.tag))?,
    };

    let staging = dest.parent().unwrap_or_else(|| Path::new("/tmp")).join(format!(
        ".staging-{}-{}",
        target.id(),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&staging).map_err(|e| format!("could not create staging dir: {e}"))?;

    let result = (|| {
        let tarball = staging.join(&asset_name);
        curl_fetch(&asset.url, Some(&tarball), DOWNLOAD_TIMEOUT)?;
        let actual =
            sha256_file(&tarball).map_err(|e| format!("could not read downloaded archive: {e}"))?;
        if actual != expected_sha256 {
            return Err(format!(
                "SHA-256 mismatch for {asset_name}: got {actual}, expected {expected_sha256}"
            ));
        }
        let (tempest, tempest_hook) = unpack_helpers_tarball_locked(&tarball, dest)?;
        Ok(ResolvedHelpers { tempest, tempest_hook, source: HelperSourceKind::GitHubRelease })
    })();
    let _ = std::fs::remove_dir_all(&staging);
    result
}

/// Safely unpack a helper tarball containing only `tempest` and `tempest-hook`.
/// Rejects path traversal, absolute paths, symlinks, and unexpected entries.
pub fn unpack_helpers_tarball(tarball: &Path, dest: &Path) -> Result<(PathBuf, PathBuf), String> {
    let lock = cache_lock(dest);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    unpack_helpers_tarball_locked(tarball, dest)
}

fn unpack_helpers_tarball_locked(
    tarball: &Path,
    dest: &Path,
) -> Result<(PathBuf, PathBuf), String> {
    let tar_path = tarball.to_string_lossy().into_owned();
    let list = run_tool(&["/usr/bin/tar", "-tzf", &tar_path], TOOL_TIMEOUT)?;
    if list.exit_code != Some(0) {
        return Err(format!("could not inspect helper archive: {}", last_line(&list)));
    }
    let mut has_tempest = false;
    let mut has_hook = false;
    for raw_entry in list.stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if raw_entry.starts_with('/') || raw_entry.split('/').any(|part| part == "..") {
            return Err(format!("refusing unsafe archive entry: {raw_entry}"));
        }
        let clean = raw_entry.strip_prefix("./").unwrap_or(raw_entry);
        match clean {
            "" | "." => {}
            "tempest" => has_tempest = true,
            "tempest-hook" => has_hook = true,
            other => return Err(format!("unexpected file in helper archive: {other}")),
        }
    }
    if !has_tempest || !has_hook {
        return Err("helper archive is missing tempest or tempest-hook".to_owned());
    }

    let tmp_unpack = dest
        .parent()
        .unwrap_or_else(|| Path::new("/tmp"))
        .join(format!(".unpack-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&tmp_unpack)
        .map_err(|e| format!("could not create unpack directory: {e}"))?;

    let unpacked = (|| {
        let unpack_str = tmp_unpack.to_string_lossy().into_owned();
        let ran = run_tool(&["/usr/bin/tar", "-xzf", &tar_path, "-C", &unpack_str], TOOL_TIMEOUT)?;
        if ran.exit_code != Some(0) {
            return Err(format!("could not unpack helper archive: {}", last_line(&ran)));
        }
        for name in ["tempest", "tempest-hook"] {
            let meta = std::fs::symlink_metadata(tmp_unpack.join(name))
                .map_err(|e| format!("missing {name} after unpack: {e}"))?;
            if !meta.file_type().is_file() {
                return Err(format!("refusing non-regular file {name} in helper archive"));
            }
        }
        // Write the manifest before publishing so `dest` is never observed
        // half-written, and never delete a valid existing cache entry out from
        // under another reader.
        write_cache_manifest(
            &tmp_unpack,
            &tmp_unpack.join("tempest"),
            &tmp_unpack.join("tempest-hook"),
        )?;
        if let Some(existing) = cached_helpers_valid(dest) {
            let _ = std::fs::remove_dir_all(&tmp_unpack);
            return Ok(existing);
        }
        let _ = std::fs::remove_dir_all(dest);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("could not create cache directory: {e}"))?;
        }
        std::fs::rename(&tmp_unpack, dest)
            .map_err(|e| format!("could not move unpacked helpers into cache: {e}"))?;
        Ok((dest.join("tempest"), dest.join("tempest-hook")))
    })();
    if unpacked.is_err() {
        let _ = std::fs::remove_dir_all(&tmp_unpack);
    }
    unpacked
}

/// Lowercase hex SHA-256 of raw bytes.
pub fn sha256_bytes(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Strict lowercase or hex 36-character UUID (`8-4-4-4-12`).
pub fn is_strict_uuid(id: &str) -> bool {
    id.len() == 36
        && id.chars().enumerate().all(|(index, c)| match index {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// Validate a session identifier reported by a remote agent's hooks.
///
/// - For `claude`, `codex`, `antigravity`: an opaque identifier (no slashes,
///   no leading `.` or `-`, ASCII alphanumeric / `-` / `_`, max 128 chars).
/// - For `pi`: an absolute path on the remote host (no control chars, no `..`
///   component, max 1024 chars); never opened on the local Mac.
pub fn validate_remote_session_id(kind: &str, raw: &str) -> Option<String> {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return None;
    }
    if kind == "pi" {
        if raw.len() > 1024 || !raw.starts_with('/') || raw.split('/').any(|part| part == "..") {
            return None;
        }
        return Some(raw.to_owned());
    }
    if raw.len() > 128
        || raw.starts_with(['-', '.'])
        || !raw.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return None;
    }
    Some(raw.to_owned())
}

/// Format a `tempest.show` label value for a remote host agent: `<counter>:id:<uuid>`.
/// Using an opaque UUID instead of a file path guarantees a remote host can
/// never ask the Mac to open an arbitrary local or remote file.
pub fn format_remote_show_label(counter: u64, uuid: &str) -> Option<String> {
    is_strict_uuid(uuid).then(|| format!("{counter}:id:{uuid}"))
}

/// Parse a `tempest.show` label value emitted by a remote host agent.
/// Returns `(counter, uuid)` only when the value has the strict `<counter>:id:<uuid>` form.
pub fn parse_remote_show_label(value: &str) -> Option<(u64, String)> {
    let (counter, rest) = value.split_once(":id:")?;
    let counter: u64 = counter.parse().ok()?;
    is_strict_uuid(rest).then(|| (counter, rest.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn host_targets_map_uname_values() {
        assert_eq!(HostTarget::from_uname("Linux", "x86_64"), Some(HostTarget::LinuxX86_64));
        assert_eq!(HostTarget::from_uname("Linux", "amd64"), Some(HostTarget::LinuxX86_64));
        assert_eq!(HostTarget::from_uname("Linux", "aarch64"), Some(HostTarget::LinuxAarch64));
        assert_eq!(HostTarget::from_uname("Linux", "arm64"), Some(HostTarget::LinuxAarch64));
        assert_eq!(HostTarget::from_uname("Darwin", "arm64"), Some(HostTarget::DarwinAarch64));
        assert_eq!(HostTarget::from_uname("Darwin", "x86_64"), Some(HostTarget::DarwinX86_64));
        assert_eq!(HostTarget::from_uname("Linux", "riscv64"), None);
        assert_eq!(HostTarget::from_uname("MINGW64_NT", "x86_64"), None);
        assert_eq!(HostTarget::LinuxAarch64.asset_name(), "tempest-helpers-linux-aarch64.tar.gz");
        assert_eq!(HostTarget::LinuxX86_64.rust_target(), "x86_64-unknown-linux-musl");
    }

    #[test]
    fn probe_output_classifies_ready_missing_mismatch_and_unsupported() {
        assert_eq!(
            parse_probe_output(
                "Linux\naarch64\n/home/me\ntempest 0.30.0 (stable)\ntempest-hook 0.30.0\n",
                "0.30.0"
            )
            .unwrap(),
            HostHelpersStatus::Ready {
                target: HostTarget::LinuxAarch64,
                home: "/home/me".into(),
                version: "0.30.0".into(),
            }
        );
        assert_eq!(
            parse_probe_output("Linux\nx86_64\n/home/me\n\n\n", "0.30.0").unwrap(),
            HostHelpersStatus::Missing { target: HostTarget::LinuxX86_64, home: "/home/me".into() }
        );
        let mismatch = parse_probe_output(
            "Darwin\narm64\n/Users/me\ntempest 0.29.0 (dev)\ntempest-hook 0.29.0\n",
            "0.30.0",
        )
        .unwrap();
        assert_eq!(
            mismatch,
            HostHelpersStatus::VersionMismatch {
                target: HostTarget::DarwinAarch64,
                home: "/Users/me".into(),
                installed_tempest: Some("0.29.0".into()),
                installed_hook: Some("0.29.0".into()),
                expected: "0.30.0".into(),
            }
        );
        assert_eq!(mismatch.installed_summary().as_deref(), Some("0.29.0"));

        // Only one binary present counts as a mismatch so the UI offers Update.
        let partial =
            parse_probe_output("Linux\nx86_64\n/home/me\ntempest 0.30.0 (stable)\n\n", "0.30.0")
                .unwrap();
        assert!(matches!(partial, HostHelpersStatus::VersionMismatch { .. }));

        assert_eq!(
            parse_probe_output("FreeBSD\namd64\n/home/me\n\n\n", "0.30.0").unwrap(),
            HostHelpersStatus::Unsupported {
                os: "FreeBSD".into(),
                arch: "amd64".into(),
                home: "/home/me".into(),
            }
        );
        assert!(parse_probe_output("Linux\nx86_64\nrelative\n\n\n", "0.30.0").is_err());

        // What it runs is known without helpers, and where there are none.
        let os = |uname: &str| {
            parse_probe_output(&format!("{uname}\n/home/me\n\n\n"), "0.30.0").unwrap().os()
        };
        assert_eq!(os("Linux\nx86_64"), Some(HostOs::Linux));
        assert_eq!(os("Linux\nriscv64"), Some(HostOs::Linux));
        assert_eq!(os("Darwin\narm64"), Some(HostOs::MacOs));
        assert_eq!(os("MINGW64_NT-10.0\nx86_64"), Some(HostOs::Windows));
        assert_eq!(os("FreeBSD\namd64"), None);
    }

    #[test]
    fn remote_session_id_and_show_label_validation_blocks_traversal() {
        assert_eq!(
            validate_remote_session_id("claude", "11111111-2222-3333-4444-555555555555").as_deref(),
            Some("11111111-2222-3333-4444-555555555555")
        );
        assert_eq!(validate_remote_session_id("claude", "/etc/passwd"), None);
        assert_eq!(validate_remote_session_id("claude", "../escape"), None);
        assert_eq!(validate_remote_session_id("claude", "-flag"), None);
        assert_eq!(
            validate_remote_session_id("codex", "sess_abc-123").as_deref(),
            Some("sess_abc-123")
        );
        assert_eq!(
            validate_remote_session_id("pi", "/home/me/.pi/sessions/s1.jsonl").as_deref(),
            Some("/home/me/.pi/sessions/s1.jsonl")
        );
        assert_eq!(validate_remote_session_id("pi", "/home/me/../etc/passwd"), None);
        assert_eq!(validate_remote_session_id("pi", "relative.jsonl"), None);

        let uuid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let label = format_remote_show_label(42, uuid).unwrap();
        assert_eq!(label, format!("42:id:{uuid}"));
        assert_eq!(parse_remote_show_label(&label), Some((42, uuid.to_owned())));
        assert_eq!(parse_remote_show_label("42:/etc/passwd"), None);
        assert_eq!(parse_remote_show_label("42:id:../etc/passwd"), None);
        assert_eq!(format_remote_show_label(1, "not-a-uuid"), None);
    }

    #[test]
    fn download_and_unpack_verifies_sha256_and_rejects_tampering() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        for name in ["tempest", "tempest-hook"] {
            let p = src.join(name);
            std::fs::write(&p, format!("#!/bin/sh\necho '{name} 0.30.0'\n")).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let asset = HostTarget::LinuxAarch64.asset_name();
        let tarball = dir.path().join(&asset);
        let status = std::process::Command::new("/usr/bin/tar")
            .args([
                "-czf",
                &tarball.to_string_lossy(),
                "-C",
                &src.to_string_lossy(),
                "tempest",
                "tempest-hook",
            ])
            .status()
            .unwrap();
        assert!(status.success());

        let hash = sha256_file(&tarball).unwrap();
        let sums = dir.path().join("SHA256SUMS");
        std::fs::write(&sums, format!("{hash}  {asset}\n")).unwrap();
        let feed = dir.path().join("release.json");
        let release = serde_json::json!({
            "tag_name": "v0.30.0",
            "draft": false,
            "prerelease": false,
            "assets": [
                { "name": asset, "browser_download_url": format!("file://{}", tarball.display()), "size": 100 },
                { "name": "SHA256SUMS", "browser_download_url": format!("file://{}", sums.display()), "size": 100 },
            ]
        });
        std::fs::write(&feed, release.to_string()).unwrap();

        let cache = dir.path().join("cache/0.30.0/linux-aarch64");
        let resolved = download_release_helpers(
            &format!("file://{}", feed.display()),
            HostTarget::LinuxAarch64,
            "0.30.0",
            &cache,
        )
        .unwrap();
        assert_eq!(resolved.source, HelperSourceKind::GitHubRelease);
        assert!(resolved.tempest.is_file());
        assert!(resolved.tempest_hook.is_file());
        assert!(cached_helpers_valid(&cache).is_some());

        // Tampered SHA256SUMS is rejected cleanly.
        std::fs::write(&sums, format!("{}  {asset}\n", "0".repeat(64))).unwrap();
        let bad_cache = dir.path().join("bad-cache");
        let err = download_release_helpers(
            &format!("file://{}", feed.display()),
            HostTarget::LinuxAarch64,
            "0.30.0",
            &bad_cache,
        )
        .unwrap_err();
        assert!(err.contains("SHA-256 mismatch"), "{err}");
        assert!(!bad_cache.exists());

        // Archive with an unexpected file is rejected.
        let evil_src = dir.path().join("evil");
        std::fs::create_dir_all(&evil_src).unwrap();
        std::fs::write(evil_src.join("tempest"), "a").unwrap();
        std::fs::write(evil_src.join("tempest-hook"), "b").unwrap();
        std::fs::write(evil_src.join("extra"), "c").unwrap();
        let evil_tar = dir.path().join("evil.tar.gz");
        assert!(
            std::process::Command::new("/usr/bin/tar")
                .args([
                    "-czf",
                    &evil_tar.to_string_lossy(),
                    "-C",
                    &evil_src.to_string_lossy(),
                    "tempest",
                    "tempest-hook",
                    "extra",
                ])
                .status()
                .unwrap()
                .success()
        );
        let err = unpack_helpers_tarball(&evil_tar, &dir.path().join("evil-dest")).unwrap_err();
        assert!(err.contains("unexpected file"), "{err}");
    }

    #[test]
    fn posix_probe_and_staging_scripts_run_locally() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let run = |script: &str, args: &[&str], stdin: Option<&[u8]>| {
            let mut cmd = std::process::Command::new("/bin/sh");
            cmd.arg("-c").arg(script).arg("_").args(args).env("HOME", &home);
            if stdin.is_some() {
                cmd.stdin(std::process::Stdio::piped());
            }
            cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
            let mut child = cmd.spawn().unwrap();
            if let Some(bytes) = stdin {
                use std::io::Write;
                child.stdin.take().unwrap().write_all(bytes).unwrap();
            }
            child.wait_with_output().unwrap()
        };

        // Initially missing.
        let out = run(PROBE_HOST_HELPERS_SCRIPT, &[], None);
        assert!(out.status.success());
        let status = parse_probe_output(&String::from_utf8_lossy(&out.stdout), "0.30.0").unwrap();
        assert!(matches!(status, HostHelpersStatus::Missing { .. }), "{status:?}");

        // Stage, append, commit with checksum and version verification.
        let paths = HostHelperPaths::from_home(&home.to_string_lossy()).unwrap();
        let token = "abcdef1234";
        let expected_stage = expected_helper_stage_dir(&paths.bin_dir(), token).unwrap();
        let init =
            run(HELPER_STAGE_INIT_SCRIPT, &[&paths.data_dir(), &paths.bin_dir(), token], None);
        assert!(init.status.success(), "{}", String::from_utf8_lossy(&init.stderr));
        let stage = String::from_utf8_lossy(&init.stdout).trim().to_owned();
        assert_eq!(stage, expected_stage);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(paths.data_dir()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "data dir must be private 0700");
        }

        let tempest_bytes = b"#!/bin/sh\necho 'tempest 0.30.0 (dev)'\n";
        let hook_bytes = b"#!/bin/sh\necho 'tempest-hook 0.30.0'\n";
        assert!(
            run(
                HELPER_STAGE_APPEND_SCRIPT,
                &[&paths.bin_dir(), token, "tempest"],
                Some(tempest_bytes)
            )
            .status
            .success()
        );
        assert!(
            run(
                HELPER_STAGE_APPEND_SCRIPT,
                &[&paths.bin_dir(), token, "tempest-hook"],
                Some(hook_bytes)
            )
            .status
            .success()
        );

        let sha = |b: &[u8]| -> String {
            use sha2::{Digest, Sha256};
            Sha256::digest(b).iter().map(|byte| format!("{byte:02x}")).collect()
        };
        let commit = run(
            HELPER_STAGE_COMMIT_SCRIPT,
            &[
                &paths.bin_dir(),
                token,
                "0.30.0",
                &sha(tempest_bytes),
                &crate::hosts::posix_cksum(tempest_bytes),
                &sha(hook_bytes),
                &crate::hosts::posix_cksum(hook_bytes),
            ],
            None,
        );
        assert!(commit.status.success(), "{}", String::from_utf8_lossy(&commit.stderr));

        // Now probed as Ready.
        let out = run(PROBE_HOST_HELPERS_SCRIPT, &[], None);
        let status = parse_probe_output(&String::from_utf8_lossy(&out.stdout), "0.30.0").unwrap();
        assert!(status.is_ready(), "{status:?}");
    }

    #[test]
    fn replacing_override_tarball_unpacks_new_contents() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let make_tar = |name: &str, marker: &str| {
            let src = dir.path().join(format!("src-{name}"));
            std::fs::create_dir_all(&src).unwrap();
            std::fs::write(src.join("tempest"), format!("#!/bin/sh\n# {marker}\n")).unwrap();
            std::fs::write(src.join("tempest-hook"), format!("#!/bin/sh\n# {marker}\n")).unwrap();
            let tar = dir.path().join(format!("{name}.tar.gz"));
            let out = std::process::Command::new("/usr/bin/tar")
                .args([
                    "-czf",
                    tar.to_str().unwrap(),
                    "-C",
                    src.to_str().unwrap(),
                    "tempest",
                    "tempest-hook",
                ])
                .output()
                .unwrap();
            assert!(out.status.success());
            tar
        };
        let t1 = make_tar("v1", "first-build");
        let t2 = make_tar("v2", "second-build");
        let d1 = cache.join(format!("0.30.0-override-{}", &sha256_file(&t1).unwrap()[..16]));
        let d2 = cache.join(format!("0.30.0-override-{}", &sha256_file(&t2).unwrap()[..16]));
        assert_ne!(d1, d2);
        let (bin1, _) = unpack_helpers_tarball(&t1, &d1).unwrap();
        let (bin2, _) = unpack_helpers_tarball(&t2, &d2).unwrap();
        assert!(std::fs::read_to_string(bin1).unwrap().contains("first-build"));
        assert!(std::fs::read_to_string(bin2).unwrap().contains("second-build"));
    }

    #[test]
    fn remote_read_mcp_page_refuses_without_safe_reader() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_string_lossy().into_owned();
        let paths = HostHelperPaths::from_home(&home).unwrap();
        let pages = std::path::PathBuf::from(paths.mcp_pages_dir());
        std::fs::create_dir_all(&pages).unwrap();
        let uuid = "12345678-1234-1234-1234-123456789abc";
        std::fs::write(pages.join(format!("{uuid}.html")), "<h1>Hello</h1>").unwrap();

        // Empty PATH has no python3 and no installed tempest helper: must fail
        // closed with exit 45 rather than falling back to unsafe shell `cat`.
        let empty_bin = dir.path().join("empty-bin");
        std::fs::create_dir_all(&empty_bin).unwrap();
        let out = std::process::Command::new("/bin/sh")
            .args(["-c", REMOTE_READ_MCP_PAGE_SCRIPT, "_", &home, uuid])
            .env("PATH", &empty_bin)
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(45),
            "expected exit 45 without safe reader, got {:?} stdout={:?} stderr={:?}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stdout.is_empty());
    }

    #[test]
    fn concurrent_helper_commits_never_leave_a_mixed_version_pair() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_string_lossy().into_owned();
        let paths = HostHelperPaths::from_home(&home).unwrap();
        let sha = |b: &[u8]| -> String {
            use sha2::{Digest, Sha256};
            Sha256::digest(b).iter().map(|byte| format!("{byte:02x}")).collect()
        };
        let stage_version = |token: &str, ver: &str| {
            let t = format!("#!/bin/sh\necho 'tempest {ver}'\n").into_bytes();
            let h = format!("#!/bin/sh\necho 'tempest-hook {ver}'\n").into_bytes();
            let init = std::process::Command::new("/bin/sh")
                .args([
                    "-c",
                    HELPER_STAGE_INIT_SCRIPT,
                    "_",
                    &paths.data_dir(),
                    &paths.bin_dir(),
                    token,
                ])
                .output()
                .unwrap();
            assert!(init.status.success());
            for (name, bytes) in [("tempest", &t), ("tempest-hook", &h)] {
                let mut child = std::process::Command::new("/bin/sh")
                    .args(["-c", HELPER_STAGE_APPEND_SCRIPT, "_", &paths.bin_dir(), token, name])
                    .stdin(std::process::Stdio::piped())
                    .spawn()
                    .unwrap();
                use std::io::Write;
                child.stdin.take().unwrap().write_all(bytes).unwrap();
                assert!(child.wait().unwrap().success());
            }
            (t, h)
        };

        let token_a = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
        let token_b = "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb";
        let (t_a, h_a) = stage_version(token_a, "0.30.0");
        let (t_b, h_b) = stage_version(token_b, "0.31.0");
        let bin = paths.bin_dir();

        let run_commit =
            |bin: String, token: String, ver: String, t_bytes: Vec<u8>, h_bytes: Vec<u8>| {
                let t_sha = sha(&t_bytes);
                let t_ck = crate::hosts::posix_cksum(&t_bytes);
                let h_sha = sha(&h_bytes);
                let h_ck = crate::hosts::posix_cksum(&h_bytes);
                std::thread::spawn(move || {
                    std::process::Command::new("/bin/sh")
                        .args([
                            "-c",
                            HELPER_STAGE_COMMIT_SCRIPT,
                            "_",
                            &bin,
                            &token,
                            &ver,
                            &t_sha,
                            &t_ck,
                            &h_sha,
                            &h_ck,
                        ])
                        .output()
                        .unwrap()
                })
            };
        let th_a = run_commit(bin.clone(), token_a.into(), "0.30.0".into(), t_a, h_a);
        let th_b = run_commit(bin.clone(), token_b.into(), "0.31.0".into(), t_b, h_b);
        let out_a = th_a.join().unwrap();
        let out_b = th_b.join().unwrap();
        assert!(out_a.status.success(), "{}", String::from_utf8_lossy(&out_a.stderr));
        assert!(out_b.status.success(), "{}", String::from_utf8_lossy(&out_b.stderr));

        let t_out = std::process::Command::new(paths.tempest()).arg("--version").output().unwrap();
        let h_out =
            std::process::Command::new(paths.tempest_hook()).arg("--version").output().unwrap();
        let t_ver = String::from_utf8_lossy(&t_out.stdout).trim().to_owned();
        let h_ver = String::from_utf8_lossy(&h_out.stdout).trim().to_owned();
        let t_num = t_ver.split_whitespace().nth(1).unwrap();
        let h_num = h_ver.split_whitespace().nth(1).unwrap();
        assert_eq!(
            t_num, h_num,
            "mixed helper versions after concurrent commits: {t_ver} vs {h_ver}"
        );
    }

    fn stage_fake_helper_pair(
        paths: &HostHelperPaths,
        token: &str,
        ver: &str,
    ) -> (Vec<u8>, Vec<u8>) {
        let t = format!("#!/bin/sh\necho 'tempest {ver}'\n").into_bytes();
        let h = format!("#!/bin/sh\necho 'tempest-hook {ver}'\n").into_bytes();
        assert!(
            std::process::Command::new("/bin/sh")
                .args([
                    "-c",
                    HELPER_STAGE_INIT_SCRIPT,
                    "_",
                    &paths.data_dir(),
                    &paths.bin_dir(),
                    token,
                ])
                .stdout(std::process::Stdio::null())
                .status()
                .unwrap()
                .success()
        );
        for (name, bytes) in [("tempest", &t), ("tempest-hook", &h)] {
            let mut child = std::process::Command::new("/bin/sh")
                .args(["-c", HELPER_STAGE_APPEND_SCRIPT, "_", &paths.bin_dir(), token, name])
                .stdin(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            use std::io::Write;
            child.stdin.take().unwrap().write_all(bytes).unwrap();
            assert!(child.wait().unwrap().success());
        }
        (t, h)
    }

    fn posix_shells_for_helper_lock_tests() -> Vec<&'static str> {
        let mut shells = vec!["/bin/sh"];
        if Path::new("/bin/dash").is_file() {
            shells.push("/bin/dash");
        }
        shells
    }

    fn wait_for_file(path: &Path, timeout: Duration) -> String {
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            if let Ok(contents) = std::fs::read_to_string(path) {
                return contents;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("timed out waiting for {}", path.display());
    }

    fn wait_child_with_timeout(
        child: &mut std::process::Child,
        timeout: Duration,
    ) -> std::process::ExitStatus {
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            if let Some(status) = child.try_wait().unwrap() {
                return status;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = child.kill();
        let _ = child.wait();
        panic!("timed out waiting for child process to exit");
    }

    #[test]
    fn sigterm_during_helper_commit_never_releases_lock_while_publishing_or_resumes_unlocked() {
        let orig_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_owned());

        for shell in posix_shells_for_helper_lock_tests() {
            // 1. Deterministic lock-wait race: deliver SIGTERM while an in-flight
            // mkdir child has been forked but has not yet executed mkdir(2).
            // The shell must wait for mkdir to finish (never orphaning it to
            // recreate .install.lock after the holder releases it), exit 143,
            // and leave the pre-held lock intact.
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().to_string_lossy().into_owned();
            let paths = HostHelperPaths::from_home(&home).unwrap();
            let token_a = "cccccccc-cccc-cccc-cccc-cccccccccccc";
            let token_b = "dddddddd-dddd-dddd-dddd-dddddddddddd";
            let (t_a, h_a) = stage_fake_helper_pair(&paths, token_a, "0.30.0");
            let (t_b, h_b) = stage_fake_helper_pair(&paths, token_b, "0.31.0");

            let lock_dir = PathBuf::from(paths.bin_dir()).join(".install.lock");
            std::fs::create_dir(&lock_dir).unwrap();

            let shim_dir = dir.path().join("shim");
            std::fs::create_dir(&shim_dir).unwrap();
            let entered = dir.path().join("entered");
            let entered_tmp = dir.path().join("entered.tmp");
            let release = dir.path().join("release");
            let shim_mkdir = shim_dir.join("mkdir");
            std::fs::write(
                &shim_mkdir,
                "#!/bin/sh\n\
                 PATH=\"$TEST_ORIG_PATH\"\n\
                 export PATH\n\
                 if [ \"$1\" = \"$TEST_LOCK_DIR\" ]; then\n\
                   printf '%s\\n' \"$$\" > \"$TEST_ENTERED_TMP\"\n\
                   mv \"$TEST_ENTERED_TMP\" \"$TEST_ENTERED\"\n\
                   i=0\n\
                   while [ ! -f \"$TEST_RELEASE\" ] && [ \"$i\" -lt 1500 ]; do\n\
                     sleep 0.02\n\
                     i=$((i + 1))\n\
                   done\n\
                 fi\n\
                 exec mkdir \"$@\"\n",
            )
            .unwrap();
            std::fs::set_permissions(&shim_mkdir, std::fs::Permissions::from_mode(0o755)).unwrap();

            let mut child_a = std::process::Command::new(shell)
                .args([
                    "-c",
                    HELPER_STAGE_COMMIT_SCRIPT,
                    "_",
                    &paths.bin_dir(),
                    token_a,
                    "0.30.0",
                    &sha256_bytes(&t_a),
                    &crate::hosts::posix_cksum(&t_a),
                    &sha256_bytes(&h_a),
                    &crate::hosts::posix_cksum(&h_a),
                ])
                .env("PATH", format!("{}:{orig_path}", shim_dir.display()))
                .env("TEST_ORIG_PATH", &orig_path)
                .env("TEST_LOCK_DIR", &lock_dir)
                .env("TEST_ENTERED", &entered)
                .env("TEST_ENTERED_TMP", &entered_tmp)
                .env("TEST_RELEASE", &release)
                .spawn()
                .unwrap();

            let _ = wait_for_file(&entered, Duration::from_secs(10));
            unsafe {
                libc::kill(child_a.id() as libc::pid_t, libc::SIGTERM);
            }
            // Give a buggy shell time to die early; with TERM trapped, the shell
            // must wait for its in-flight mkdir child rather than orphaning it.
            std::thread::sleep(Duration::from_millis(50));
            let exited_early = child_a.try_wait().unwrap();
            std::fs::write(&release, b"go").unwrap();
            let status_a = match exited_early {
                Some(status) => status,
                None => wait_child_with_timeout(&mut child_a, Duration::from_secs(10)),
            };
            assert!(
                exited_early.is_none(),
                "{shell}: waiter exited early ({exited_early:?}) while mkdir was still in flight"
            );
            assert_eq!(status_a.code(), Some(143), "{shell}: expected clean TERM exit 143");
            assert!(
                lock_dir.is_dir(),
                "{shell}: terminated waiter deleted another installer's lock!"
            );
            std::fs::remove_dir(&lock_dir).unwrap();
            assert!(
                !lock_dir.exists(),
                "{shell}: orphaned mkdir recreated lock after holder released it"
            );

            // Now commit B succeeds cleanly (unshimmed) and installs matching 0.31.0 pair.
            let out_b = std::process::Command::new(shell)
                .args([
                    "-c",
                    HELPER_STAGE_COMMIT_SCRIPT,
                    "_",
                    &paths.bin_dir(),
                    token_b,
                    "0.31.0",
                    &sha256_bytes(&t_b),
                    &crate::hosts::posix_cksum(&t_b),
                    &sha256_bytes(&h_b),
                    &crate::hosts::posix_cksum(&h_b),
                ])
                .output()
                .unwrap();
            assert!(
                out_b.status.success(),
                "{shell}: commit B failed: {}",
                String::from_utf8_lossy(&out_b.stderr)
            );
            assert!(!lock_dir.exists());
            let t_out =
                std::process::Command::new(paths.tempest()).arg("--version").output().unwrap();
            let h_out =
                std::process::Command::new(paths.tempest_hook()).arg("--version").output().unwrap();
            assert_eq!(String::from_utf8_lossy(&t_out.stdout).trim(), "tempest 0.31.0");
            assert_eq!(String::from_utf8_lossy(&h_out.stdout).trim(), "tempest-hook 0.31.0");

            // 2. Unshimmed lock-wait SIGTERM under real timing: verify the unmodified
            // commit script never leaves an orphaned lock for a subsequent commit.
            let dir2 = tempfile::tempdir().unwrap();
            let home2 = dir2.path().to_string_lossy().into_owned();
            let paths2 = HostHelperPaths::from_home(&home2).unwrap();
            let (t_a2, h_a2) = stage_fake_helper_pair(&paths2, token_a, "0.30.0");
            let (t_b2, h_b2) = stage_fake_helper_pair(&paths2, token_b, "0.31.0");
            let lock_dir2 = PathBuf::from(paths2.bin_dir()).join(".install.lock");
            std::fs::create_dir(&lock_dir2).unwrap();

            let mut child_a2 = std::process::Command::new(shell)
                .args([
                    "-c",
                    HELPER_STAGE_COMMIT_SCRIPT,
                    "_",
                    &paths2.bin_dir(),
                    token_a,
                    "0.30.0",
                    &sha256_bytes(&t_a2),
                    &crate::hosts::posix_cksum(&t_a2),
                    &sha256_bytes(&h_a2),
                    &crate::hosts::posix_cksum(&h_a2),
                ])
                .spawn()
                .unwrap();
            std::thread::sleep(Duration::from_millis(150));
            unsafe {
                libc::kill(child_a2.id() as libc::pid_t, libc::SIGTERM);
            }
            let status_a2 = wait_child_with_timeout(&mut child_a2, Duration::from_secs(10));
            assert!(!status_a2.success(), "{shell}: terminated waiter must not succeed");
            assert!(
                lock_dir2.is_dir(),
                "{shell}: terminated waiter deleted another installer's lock!"
            );
            std::fs::remove_dir(&lock_dir2).unwrap();

            let out_b2 = std::process::Command::new(shell)
                .args([
                    "-c",
                    HELPER_STAGE_COMMIT_SCRIPT,
                    "_",
                    &paths2.bin_dir(),
                    token_b,
                    "0.31.0",
                    &sha256_bytes(&t_b2),
                    &crate::hosts::posix_cksum(&t_b2),
                    &sha256_bytes(&h_b2),
                    &crate::hosts::posix_cksum(&h_b2),
                ])
                .output()
                .unwrap();
            assert!(
                out_b2.status.success(),
                "{shell}: unshimmed commit B failed: {}",
                String::from_utf8_lossy(&out_b2.stderr)
            );
            assert!(!lock_dir2.exists());
            let t_out2 =
                std::process::Command::new(paths2.tempest()).arg("--version").output().unwrap();
            let h_out2 = std::process::Command::new(paths2.tempest_hook())
                .arg("--version")
                .output()
                .unwrap();
            assert_eq!(String::from_utf8_lossy(&t_out2.stdout).trim(), "tempest 0.31.0");
            assert_eq!(String::from_utf8_lossy(&h_out2.stdout).trim(), "tempest-hook 0.31.0");
        }
    }

    #[test]
    fn sigterm_during_helper_commit_lock_acquisition_releases_acquired_lock() {
        let orig_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_owned());

        for shell in posix_shells_for_helper_lock_tests() {
            // Deliver SIGTERM to BOTH the commit shell and its mkdir child right
            // after mkdir(2) has created .install.lock and before mkdir exits,
            // and then deliver a second SIGTERM to both the shell and its rmdir
            // child inside the EXIT trap. Because mkdir ignores INT/TERM in its
            // subshell, the parent traps TERM before the loop, and the EXIT trap
            // masks INT/TERM before running release_lock, both mkdir and rmdir
            // finish cleanly so .install.lock is never leaked.
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().to_string_lossy().into_owned();
            let paths = HostHelperPaths::from_home(&home).unwrap();
            let token_a = "eeeeeeee-eeee-eeee-eeee-eeeeeeeeeeee";
            let token_b = "ffffffff-ffff-ffff-ffff-ffffffffffff";
            let (t_a, h_a) = stage_fake_helper_pair(&paths, token_a, "0.30.0");
            let (t_b, h_b) = stage_fake_helper_pair(&paths, token_b, "0.31.0");

            let lock_dir = PathBuf::from(paths.bin_dir()).join(".install.lock");
            let shim_dir = dir.path().join("shim");
            std::fs::create_dir(&shim_dir).unwrap();
            let acquired = dir.path().join("acquired");
            let acquired_tmp = dir.path().join("acquired.tmp");
            let release = dir.path().join("release");
            let rmdir_entered = dir.path().join("rmdir-entered");
            let rmdir_entered_tmp = dir.path().join("rmdir-entered.tmp");
            let rmdir_release = dir.path().join("rmdir-release");
            let shim_mkdir = shim_dir.join("mkdir");
            std::fs::write(
                &shim_mkdir,
                "#!/bin/sh\n\
                 PATH=\"$TEST_ORIG_PATH\"\n\
                 export PATH\n\
                 mkdir \"$@\"\n\
                 rc=$?\n\
                 if [ \"$1\" = \"$TEST_LOCK_DIR\" ]; then\n\
                   printf '%s\\n' \"$$\" > \"$TEST_ACQUIRED_TMP\"\n\
                   mv \"$TEST_ACQUIRED_TMP\" \"$TEST_ACQUIRED\"\n\
                   i=0\n\
                   while [ ! -f \"$TEST_RELEASE\" ] && [ \"$i\" -lt 1500 ]; do\n\
                     sleep 0.02\n\
                     i=$((i + 1))\n\
                   done\n\
                 fi\n\
                 exit \"$rc\"\n",
            )
            .unwrap();
            std::fs::set_permissions(&shim_mkdir, std::fs::Permissions::from_mode(0o755)).unwrap();
            let shim_rmdir = shim_dir.join("rmdir");
            std::fs::write(
                &shim_rmdir,
                "#!/bin/sh\n\
                 PATH=\"$TEST_ORIG_PATH\"\n\
                 export PATH\n\
                 if [ \"$1\" = \"$TEST_LOCK_DIR\" ]; then\n\
                   printf '%s\\n' \"$$\" > \"$TEST_RMDIR_ENTERED_TMP\"\n\
                   mv \"$TEST_RMDIR_ENTERED_TMP\" \"$TEST_RMDIR_ENTERED\"\n\
                   i=0\n\
                   while [ ! -f \"$TEST_RMDIR_RELEASE\" ] && [ \"$i\" -lt 1500 ]; do\n\
                     sleep 0.02\n\
                     i=$((i + 1))\n\
                   done\n\
                 fi\n\
                 exec rmdir \"$@\"\n",
            )
            .unwrap();
            std::fs::set_permissions(&shim_rmdir, std::fs::Permissions::from_mode(0o755)).unwrap();

            let mut child_a = std::process::Command::new(shell)
                .args([
                    "-c",
                    HELPER_STAGE_COMMIT_SCRIPT,
                    "_",
                    &paths.bin_dir(),
                    token_a,
                    "0.30.0",
                    &sha256_bytes(&t_a),
                    &crate::hosts::posix_cksum(&t_a),
                    &sha256_bytes(&h_a),
                    &crate::hosts::posix_cksum(&h_a),
                ])
                .env("PATH", format!("{}:{orig_path}", shim_dir.display()))
                .env("TEST_ORIG_PATH", &orig_path)
                .env("TEST_LOCK_DIR", &lock_dir)
                .env("TEST_ACQUIRED", &acquired)
                .env("TEST_ACQUIRED_TMP", &acquired_tmp)
                .env("TEST_RELEASE", &release)
                .env("TEST_RMDIR_ENTERED", &rmdir_entered)
                .env("TEST_RMDIR_ENTERED_TMP", &rmdir_entered_tmp)
                .env("TEST_RMDIR_RELEASE", &rmdir_release)
                .spawn()
                .unwrap();

            let mkdir_pid: libc::pid_t =
                wait_for_file(&acquired, Duration::from_secs(10)).trim().parse().unwrap();
            assert!(mkdir_pid > 1, "{shell}: invalid mkdir shim pid {mkdir_pid}");
            assert!(lock_dir.is_dir(), "{shell}: mkdir should have created the lock");

            unsafe {
                libc::kill(mkdir_pid, libc::SIGTERM);
                libc::kill(child_a.id() as libc::pid_t, libc::SIGTERM);
            }
            std::fs::write(&release, b"go").unwrap();

            // Wait for EXIT trap cleanup to enter rmdir, then send a second SIGTERM
            // to both the shell and rmdir child to verify INT/TERM masking in EXIT.
            let rmdir_pid: libc::pid_t =
                wait_for_file(&rmdir_entered, Duration::from_secs(10)).trim().parse().unwrap();
            assert!(rmdir_pid > 1, "{shell}: invalid rmdir shim pid {rmdir_pid}");
            unsafe {
                libc::kill(rmdir_pid, libc::SIGTERM);
                libc::kill(child_a.id() as libc::pid_t, libc::SIGTERM);
            }
            std::fs::write(&rmdir_release, b"go").unwrap();

            let status_a = wait_child_with_timeout(&mut child_a, Duration::from_secs(10));
            assert_eq!(status_a.code(), Some(143), "{shell}: expected clean TERM exit 143");
            assert!(
                !lock_dir.exists(),
                "{shell}: mid-acquisition or EXIT-cleanup SIGTERM leaked .install.lock behind!"
            );
            assert!(
                !Path::new(&paths.tempest()).exists() && !Path::new(&paths.tempest_hook()).exists(),
                "{shell}: interrupted commit must not publish helpers"
            );

            // Subsequent commit B acquires the lock cleanly and installs 0.31.0.
            let out_b = std::process::Command::new(shell)
                .args([
                    "-c",
                    HELPER_STAGE_COMMIT_SCRIPT,
                    "_",
                    &paths.bin_dir(),
                    token_b,
                    "0.31.0",
                    &sha256_bytes(&t_b),
                    &crate::hosts::posix_cksum(&t_b),
                    &sha256_bytes(&h_b),
                    &crate::hosts::posix_cksum(&h_b),
                ])
                .output()
                .unwrap();
            assert!(
                out_b.status.success(),
                "{shell}: commit B failed after mid-acquisition SIGTERM: {}",
                String::from_utf8_lossy(&out_b.stderr)
            );
            assert!(!lock_dir.exists());
            let t_out =
                std::process::Command::new(paths.tempest()).arg("--version").output().unwrap();
            let h_out =
                std::process::Command::new(paths.tempest_hook()).arg("--version").output().unwrap();
            assert_eq!(String::from_utf8_lossy(&t_out.stdout).trim(), "tempest 0.31.0");
            assert_eq!(String::from_utf8_lossy(&h_out.stdout).trim(), "tempest-hook 0.31.0");
        }
    }

    #[test]
    fn sigterm_during_helper_commit_publication_completes_swap_under_lock() {
        let orig_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_owned());

        for shell in posix_shells_for_helper_lock_tests() {
            // Gate the first publication move (`mv -f -- "$stage/tempest" "$bin/tempest"`)
            // and deliver SIGTERM to both commit A and its mv child while commit B
            // contends for .install.lock. Because publication masks INT/TERM,
            // commit A must keep holding the lock, finish publishing its matching
            // pair, and only then release the lock for commit B to publish 0.31.0.
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().to_string_lossy().into_owned();
            let paths = HostHelperPaths::from_home(&home).unwrap();
            let token_a = "11111111-1111-1111-1111-111111111111";
            let token_b = "22222222-2222-2222-2222-222222222222";
            let (t_a, h_a) = stage_fake_helper_pair(&paths, token_a, "0.30.0");
            let (t_b, h_b) = stage_fake_helper_pair(&paths, token_b, "0.31.0");

            let lock_dir = PathBuf::from(paths.bin_dir()).join(".install.lock");
            let shim_dir = dir.path().join("shim");
            std::fs::create_dir(&shim_dir).unwrap();
            let pub_entered = dir.path().join("pub-entered");
            let pub_entered_tmp = dir.path().join("pub-entered.tmp");
            let pub_release = dir.path().join("pub-release");
            let shim_mv = shim_dir.join("mv");
            std::fs::write(
                &shim_mv,
                "#!/bin/sh\n\
                 PATH=\"$TEST_ORIG_PATH\"\n\
                 export PATH\n\
                 mv \"$@\"\n\
                 rc=$?\n\
                 last=''\n\
                 for arg in \"$@\"; do last=$arg; done\n\
                 if [ \"$last\" = \"$TEST_TEMPEST_BIN\" ]; then\n\
                   printf '%s\\n' \"$$\" > \"$TEST_PUB_ENTERED_TMP\"\n\
                   mv \"$TEST_PUB_ENTERED_TMP\" \"$TEST_PUB_ENTERED\"\n\
                   i=0\n\
                   while [ ! -f \"$TEST_PUB_RELEASE\" ] && [ \"$i\" -lt 1500 ]; do\n\
                     sleep 0.02\n\
                     i=$((i + 1))\n\
                   done\n\
                 fi\n\
                 exit \"$rc\"\n",
            )
            .unwrap();
            std::fs::set_permissions(&shim_mv, std::fs::Permissions::from_mode(0o755)).unwrap();

            let mut child_a = std::process::Command::new(shell)
                .args([
                    "-c",
                    HELPER_STAGE_COMMIT_SCRIPT,
                    "_",
                    &paths.bin_dir(),
                    token_a,
                    "0.30.0",
                    &sha256_bytes(&t_a),
                    &crate::hosts::posix_cksum(&t_a),
                    &sha256_bytes(&h_a),
                    &crate::hosts::posix_cksum(&h_a),
                ])
                .env("PATH", format!("{}:{orig_path}", shim_dir.display()))
                .env("TEST_ORIG_PATH", &orig_path)
                .env("TEST_TEMPEST_BIN", paths.tempest())
                .env("TEST_PUB_ENTERED", &pub_entered)
                .env("TEST_PUB_ENTERED_TMP", &pub_entered_tmp)
                .env("TEST_PUB_RELEASE", &pub_release)
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();

            let mv_pid: libc::pid_t =
                wait_for_file(&pub_entered, Duration::from_secs(10)).trim().parse().unwrap();
            assert!(mv_pid > 1, "{shell}: invalid mv shim pid {mv_pid}");
            assert!(lock_dir.is_dir(), "{shell}: lock must be held during publication");

            // Launch contending commit B while commit A is mid-publication.
            let bin_b = paths.bin_dir();
            let t_b_sha = sha256_bytes(&t_b);
            let t_b_ck = crate::hosts::posix_cksum(&t_b);
            let h_b_sha = sha256_bytes(&h_b);
            let h_b_ck = crate::hosts::posix_cksum(&h_b);
            let th_b = std::thread::spawn(move || {
                std::process::Command::new(shell)
                    .args([
                        "-c",
                        HELPER_STAGE_COMMIT_SCRIPT,
                        "_",
                        &bin_b,
                        token_b,
                        "0.31.0",
                        &t_b_sha,
                        &t_b_ck,
                        &h_b_sha,
                        &h_b_ck,
                    ])
                    .output()
                    .unwrap()
            });

            // Deliver SIGTERM to both commit A and its publication child while B contends.
            unsafe {
                libc::kill(mv_pid, libc::SIGTERM);
                libc::kill(child_a.id() as libc::pid_t, libc::SIGTERM);
            }
            std::thread::sleep(Duration::from_millis(80));
            let exited_mid_pub = child_a.try_wait().unwrap();
            let lock_still_held = lock_dir.is_dir();
            std::fs::write(&pub_release, b"go").unwrap();

            let status_a = match exited_mid_pub {
                Some(status) => status,
                None => wait_child_with_timeout(&mut child_a, Duration::from_secs(10)),
            };
            let out_b = th_b.join().unwrap();

            assert!(
                exited_mid_pub.is_none(),
                "{shell}: commit A exited mid-publication ({exited_mid_pub:?}) on SIGTERM"
            );
            assert!(lock_still_held, "{shell}: SIGTERM released .install.lock mid-publication");
            assert!(status_a.success(), "{shell}: commit A must finish publication atomically");
            assert!(
                out_b.status.success(),
                "{shell}: contending commit B failed: {}",
                String::from_utf8_lossy(&out_b.stderr)
            );
            assert!(!lock_dir.exists());
            let t_out =
                std::process::Command::new(paths.tempest()).arg("--version").output().unwrap();
            let h_out =
                std::process::Command::new(paths.tempest_hook()).arg("--version").output().unwrap();
            assert_eq!(String::from_utf8_lossy(&t_out.stdout).trim(), "tempest 0.31.0");
            assert_eq!(String::from_utf8_lossy(&h_out.stdout).trim(), "tempest-hook 0.31.0");
        }
    }
}
