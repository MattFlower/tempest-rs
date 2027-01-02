//! Other machines, reached over ssh.
//!
//! herdr-core does the reaching: a machine is one of its `machine`s, added
//! by an ssh target, and a terminal there is `machine/t7`. What is here is
//! Tempest's side: how a folder on another machine is named wherever a
//! worktree path is used, which folders the user has added, the host
//! aliases of `~/.ssh/config` to offer, and the line that starts an agent
//! there.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::agents::{
    antigravity_args_override_settings, antigravity_remote_trust_settings, shell_quote,
    vibe_args_has_trust,
};
use crate::config::{Paths, write_atomic};
use crate::file_tree::{self, DEFAULT_IGNORED_DIRS, DirEntry};
use crate::host_helpers::{HostHelperPaths, normalize_version, validate_remote_session_id};
use crate::host_worktrees::RemoteId;

const PREFIX: &str = "ssh://";

fn is_machine_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with(['-', '.'])
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

/// Whether a worktree path names a folder on another machine.
///
/// Worktree ids, saved tabs and terminal labels are keyed by path. A
/// path of this form keeps machines apart in all of them, and code that
/// mistakes one for a local path fails (no such file) rather than
/// touching a local folder of the same name.
pub fn is_host_path(path: &str) -> bool {
    path.starts_with(PREFIX)
}

/// Whether a path is `C:/…`, as git and herdr-core write those of a machine
/// that runs Windows.
pub(crate) fn is_drive_path(path: &str) -> bool {
    matches!(path.as_bytes(), [drive, b':', b'/', ..] if drive.is_ascii_alphabetic())
}

/// Whether a path is a full one on another machine: from `/`, or from `C:/`
/// where that runs Windows.
pub fn is_full_path_there(path: &str) -> bool {
    path.starts_with('/') || is_drive_path(path)
}

/// Whether `typed` is written as a path that only Windows understands: a
/// drive (`C:/…`, `c:\…`) or a network share written with backslashes
/// (`\\server\share`, `\\server\share\…`).
pub fn is_windows_only_path(typed: &str) -> bool {
    let forward = typed.replace('\\', "/");
    is_drive_path(&forward) || (typed.starts_with("\\\\") && is_share_path(&forward))
}

/// A folder's full path there as someone typed it: `c:\Users\me` is
/// `C:/Users/me` and `\\server\share\App` is `//server/share/App`, as git
/// would say them. Paths that start with `/` (or `//`) keep any `\` as part
/// of a folder's name.
pub fn typed_path_there(typed: &str) -> String {
    let mut forward = typed.replace('\\', "/");
    if is_drive_path(&forward) {
        forward[..1].make_ascii_uppercase();
        return forward;
    }
    if typed.starts_with("\\\\") && is_share_path(&forward) {
        return forward;
    }
    typed.to_owned()
}

/// A folder's full path without a `/` at its end, but for a root's (`/`,
/// `C:/`).
fn without_last_slash(folder: &str) -> &str {
    let root = if is_drive_path(folder) { "C:/".len() } else { 1 };
    let trimmed = folder.trim_end_matches('/').len();
    &folder[..trimmed.max(root).min(folder.len())]
}

/// A path whose last `/` was taken off. The root of a drive gets it back: `D:`
/// alone is not a full path.
pub(crate) fn whole_drive(path: &str) -> String {
    let root = format!("{path}/");
    if root.len() == "D:/".len() && is_drive_path(&root) { root } else { path.to_owned() }
}

/// Whether a path is one that only the shell of Git for Windows understands
/// (`/c/Users/me`, `/tmp`). What is started in it is started by Windows.
pub fn is_git_shell_path(path: &str) -> bool {
    path.starts_with('/') && !path.starts_with("//")
}

/// The `//server/share` root of a network share path (`//server/share` or
/// `//server/share/…`), where neither the server nor the share name is empty
/// or `.`/`..`.
pub fn share_root(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("//")?;
    let (server, after_server) = rest.split_once('/')?;
    if matches!(server, "" | "." | "..") {
        return None;
    }
    let share = after_server.split_once('/').map_or(after_server, |(share, _)| share);
    if matches!(share, "" | "." | "..") {
        return None;
    }
    Some(&path[..2 + server.len() + 1 + share.len()])
}

/// Whether a path is `//server/share` or `//server/share/…`, as one on a
/// network share is written where Windows runs. Elsewhere it is the same as
/// with one `/`.
fn is_share_path(path: &str) -> bool {
    share_root(path).is_some()
}

/// Exit code of [`find_folder_line`] and [`LIST_FOLDERS_SCRIPT`] when the
/// path is a Windows one (`C:/…`, or `\\server\share…` typed with backslashes)
/// and the machine does not run Windows.
pub const NOT_WINDOWS_PATH_EXIT: i32 = 22;

/// Finds the folder `$1` (`C:/…`, `//server/share/…`) on a machine that runs
/// Windows, and prints the path to keep it under. There a folder usually answers
/// to its name in any capitals, but not in every folder, so each name is looked
/// up in the folder that holds it: one that is there as given is right. Names
/// that cannot be listed stay as given, and so do a server's and a share's:
/// those are the same in any capitals, git writes them as they were first
/// connected to, and to list them can take seconds. Without a locale the shell
/// knows no capitals but those of ASCII, and none may be set there.
///
/// The other arguments are full paths too, and the first that leads to the same
/// folder is printed instead. `-ef` alone does not tell: on a share that has no
/// Windows permissions, such as WSL's (`//wsl$/…`), the shell does not trust the
/// files' numbers and goes by the path in capitals, so `App` and `app` are one
/// folder to it where there are both. A drive can be such a share too. So the
/// names that are listed have to be the same (`names`, with `?`, which is in no
/// name there, for one that is not listed). If the first is the very path that is
/// looked for, nothing is listed: on a share that can take long.
///
/// Elsewhere there is no `C:/`, and `//` is `/`: such a path is printed as given.
const FIND_ON_WINDOWS_SCRIPT: &str = "\
case $(uname -s) in
  MINGW*|MSYS*|CYGWIN*) ;;
  *)
    case ${windows_only-0}:$1 in 0://*) ;; *) exit 22 ;; esac
    [ -d \"$1\" ] || exit 1
    printf '\\n%s/' \"$1\"
    exit 0
    ;;
esac
[ -d \"$1\" ] || exit 1
if [ \"$1\" = \"${2-}\" ]; then printf '\\n%s/' \"$1\"; exit 0; fi
LC_ALL=C.UTF-8
shopt -s nocasematch
look_up() {
  found=${1%%/*}
  rest=${1#*/}/
  names=
  as_given=0
  case $1 in //*) found=/; as_given=2 ;; esac
  while [ -n \"$rest\" ]; do
    name=${rest%%/*}
    rest=${rest#*/}
    case $name in ''|.) continue ;; esac
    if [ $as_given -gt 0 ]; then
      as_given=$((as_given - 1))
      found=$found/$name
      continue
    fi
    there=
    for entry in \"$found\"/* \"$found\"/.*; do
      entry=${entry##*/}
      if [ \"$entry\" = \"$name\" ]; then there=$name; break; fi
      case $entry in \"$name\") there=$entry ;; esac
    done
    found=$found/${there:-$name}
    names=$names/${there:-?}
  done
}
folder=$1
shift
look_up \"$folder\"
folder_found=$found
folder_names=$names
for kept; do
  [ \"$kept\" -ef \"$folder\" ] || continue
  look_up \"$kept\"
  if [ \"$names\" = \"$folder_names\" ]; then printf '\\n%s/' \"$kept\"; exit 0; fi
done
printf '\\n%s/' \"$folder_found\"";

/// A shell line that succeeds if there is a folder at this full path. For `C:/…`
/// and `//server/share/…` it also prints the path to keep the folder under
/// ([`found_folder`]): on Windows the one of `alike` ([`HostFolders::alike`]) that
/// is this folder, or else this path in the capitals the folders really have.
/// `C:/…` is a full path on Windows only, and so is a share typed with
/// backslashes (`windows_only`): elsewhere the line exits with
/// [`NOT_WINDOWS_PATH_EXIT`].
pub fn find_folder_line(path: &str, alike: &[String], windows_only: bool) -> String {
    if !windows_only && !is_drive_path(path) && !is_share_path(path) {
        return format!("test -d {}", shell_quote(path));
    }
    let paths = [without_last_slash(path)].into_iter().chain(alike.iter().map(String::as_str));
    let quoted: Vec<String> = paths.map(shell_quote).collect();
    let only = usize::from(windows_only);
    format!("windows_only={only}\nset -- {}\n{FIND_ON_WINDOWS_SCRIPT}", quoted.join(" "))
}

/// The names in a path, in capitals. Not in small letters: `Σ` has another one
/// at the end of a word.
fn names_in_capitals(path: &str) -> Vec<String> {
    let names = path.split('/').filter(|name| !matches!(*name, "" | "."));
    names.map(str::to_uppercase).collect()
}

/// The path to keep the folder at `path` under, once [`find_folder_line`] has
/// found it: the last line it printed, for one on a drive or a share. Not if
/// that is another path, which something else has printed.
pub fn found_folder(path: &str, printed: &str) -> String {
    let last = printed.lines().next_back().unwrap_or_default();
    let is_found = [is_drive_path, is_share_path].iter().any(|is| is(path) && is(last))
        && names_in_capitals(path) == names_in_capitals(last);
    without_last_slash(if is_found { last } else { path }).to_owned()
}

/// What a host, or herdr-core about one, gave as the reason something failed, to
/// be shown: hides credentials in addresses as well as non-address secrets such
/// as `Authorization:` headers, tokens, and secret assignments.
pub fn shown_reason(said: &str) -> String {
    crate::redact::without_secrets_in_output(said)
}

/// `ssh://<machine>/<absolute path there>`, with a `/` before the drive on a
/// machine that runs Windows (`ssh://box/C:/Users/me`); none for a name or a
/// path that would not survive the round trip.
pub fn host_path(machine: &str, absolute: &str) -> Option<String> {
    if !is_machine_name(machine) || !fits_host_path(absolute) {
        return None;
    }
    let before = if is_drive_path(absolute) { "/" } else { "" };
    Some(format!("{PREFIX}{machine}{before}{absolute}"))
}

/// Whether [`host_path`] can have this path: a full one, but not in a folder
/// `/C:`, which would read as a drive.
pub(crate) fn fits_host_path(absolute: &str) -> bool {
    let from_root = absolute.strip_prefix('/');
    is_drive_path(absolute) || from_root.is_some_and(|path| !is_drive_path(path))
}

/// The machine and the path there; none for a local or malformed path.
pub fn parse_host_path(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix(PREFIX)?;
    let slash = rest.find('/')?;
    let (machine, absolute) = rest.split_at(slash);
    let absolute =
        absolute.strip_prefix('/').filter(|path| is_drive_path(path)).unwrap_or(absolute);
    is_machine_name(machine).then_some((machine, absolute))
}

/// Join a relative path onto an absolute path on a remote machine, handling
/// `/` without doubling slashes.
pub fn join_remote_path(dir: &str, relative: &str) -> String {
    let relative = relative.trim_start_matches('/');
    if relative.is_empty() {
        return dir.to_owned();
    }
    if dir == "/" || dir.ends_with('/') {
        format!("{dir}{relative}")
    } else {
        format!("{dir}/{relative}")
    }
}

/// Join a relative path onto a host path (`ssh://machine/dir`), handling
/// the root `ssh://machine/` without doubling slashes.
pub fn join_host_path(base: &str, relative: &str) -> String {
    let relative = relative.trim_start_matches('/');
    if relative.is_empty() {
        return base.to_owned();
    }
    if base.ends_with('/') { format!("{base}{relative}") } else { format!("{base}/{relative}") }
}

/// The relative path of `full` inside a host worktree `root`, rejecting
/// empty paths, different machines, or `..` components.
pub fn host_relative_path<'a>(root: &str, full: &'a str) -> Option<&'a str> {
    let (root_machine, root_dir) = parse_host_path(root)?;
    let (full_machine, full_path) = parse_host_path(full)?;
    if root_machine != full_machine {
        return None;
    }
    let relative = if root_dir == "/" {
        full_path.strip_prefix('/')?
    } else {
        let trimmed = root_dir.trim_end_matches('/');
        full_path.strip_prefix(trimmed)?.strip_prefix('/')?
    };
    if relative.is_empty() || relative.split('/').any(|part| part.is_empty() || part == "..") {
        return None;
    }
    Some(relative)
}

/// The parent directory of a host path (`ssh://box/a/b` -> `ssh://box/a`,
/// `ssh://box/a` -> `ssh://box/`). `None` for the root `ssh://box/`, a drive's
/// (`ssh://box/C:/`), or a local path.
pub fn host_parent_dir(path: &str) -> Option<String> {
    let (machine, remote) = parse_host_path(path)?;
    let slash = remote.trim_end_matches('/').rfind('/')?;
    host_path(machine, without_last_slash(&remote[..=slash]))
}

/// The command that opens a file in a terminal editor on another machine
/// through its login shell. Returns `None` for local GUI editors (`code`,
/// `zed`) that cannot run over SSH, so the caller can fall back to the
/// built-in editor.
pub fn remote_editor_command(
    editor: &str,
    remote_path: &str,
    line: Option<u32>,
) -> Option<Vec<String>> {
    if matches!(editor, "code" | "zed") {
        return None;
    }
    let line = line.filter(|line| *line > 0);
    let args = match (editor, line) {
        ("hx", Some(line)) => vec![format!("{remote_path}:{line}")],
        (_, Some(line)) => vec![format!("+{line}"), remote_path.to_owned()],
        (_, None) => vec![remote_path.to_owned()],
    };
    Some(vec!["/bin/sh".to_owned(), "-c".to_owned(), login_line(editor, &args)])
}

/// POSIX.1-2001 `cksum` CRC-32 and byte length, formatted identically to
/// `cksum < file` (`"<crc> <len>"`). Used to verify remote file contents
/// against unseen same-second or same-size edits before saving.
pub fn posix_cksum(bytes: &[u8]) -> String {
    const POLY: u32 = 0x04c1_1db7;
    let mut crc: u32 = 0;
    let mut feed = |byte: u8| {
        crc ^= u32::from(byte) << 24;
        for _ in 0..8 {
            if (crc & 0x8000_0000) != 0 {
                crc = (crc << 1) ^ POLY;
            } else {
                crc <<= 1;
            }
        }
    };
    for &byte in bytes {
        feed(byte);
    }
    let mut n = bytes.len();
    while n > 0 {
        feed((n & 0xff) as u8);
        n >>= 8;
    }
    format!("{} {}", !crc, bytes.len())
}

/// POSIX `/bin/sh` script (`$1` = directory) that lists entries as NUL-terminated
/// `<d|l|f>\t<name>` records. Exit codes: 2 not found, 3 not a directory, 4
/// permission denied.
pub const LIST_DIR_SCRIPT: &str = "\
if [ ! -e \"$1\" ]; then exit 2; fi
if [ ! -d \"$1\" ]; then exit 3; fi
if [ ! -r \"$1\" ]; then exit 4; fi
cd -- \"$1\" || exit 4
for f in .* *; do
  [ \"$f\" = \".\" ] || [ \"$f\" = \"..\" ] && continue
  [ -e \"$f\" ] || [ -L \"$f\" ] || continue
  if [ -L \"$f\" ]; then t=l
  elif [ -d \"$f\" ]; then t=d
  else t=f
  fi
  printf '%s\\t%s\\0' \"$t\" \"$f\"
done";

/// POSIX `/bin/sh` script (`$1` = file) that prints a lightweight change stamp
/// (`mtime:size:inode`), following symlinks, on both Linux and macOS/BSD.
/// Exit code 2 means the file is missing.
pub const STAT_SCRIPT: &str = "\
[ -e \"$1\" ] || exit 2
stat -L -c '%Y:%s:%i' \"$1\" 2>/dev/null || stat -L -f '%m:%z:%i' \"$1\" 2>/dev/null";

/// POSIX `/bin/sh` script (`$1` = worktree root, `$2` = relative path inside root)
/// that walks intermediate directories from `$1`, rejecting any ancestor symlink
/// (exit 18), and creates a new empty file without clobbering.
/// Exit codes: 2 parent missing, 17 already exists, 18 symlink ancestor, 22 invalid path.
pub const CREATE_FILE_SCRIPT: &str = "\
case \"$2\" in ''|/*|*/|..|../*|*/..|*/../*) exit 22;; esac
[ -d \"$1\" ] || exit 2
cur=\"$1\"
parent=\"${2%/*}\"
if [ \"$parent\" != \"$2\" ]; then
  rest=\"$parent\"
  while [ -n \"$rest\" ]; do
    part=\"${rest%%/*}\"
    cur=\"${cur%/}/$part\"
    [ -L \"$cur\" ] && exit 18
    [ -d \"$cur\" ] || exit 2
    if [ \"$rest\" = \"$part\" ]; then break; fi
    rest=\"${rest#*/}\"
  done
fi
target=\"${cur%/}/${2##*/}\"
[ ! -e \"$target\" ] && [ ! -L \"$target\" ] || exit 17
(set -C; : > \"$target\")";

/// POSIX `/bin/sh` script (`$1` = worktree root, `$2` = relative path inside root)
/// that walks intermediate directories from `$1`, rejecting any ancestor symlink
/// (exit 18), and creates a new directory.
/// Exit codes: 2 parent missing, 17 already exists, 18 symlink ancestor, 22 invalid path.
pub const CREATE_DIR_SCRIPT: &str = "\
case \"$2\" in ''|/*|*/|..|../*|*/..|*/../*) exit 22;; esac
[ -d \"$1\" ] || exit 2
cur=\"$1\"
parent=\"${2%/*}\"
if [ \"$parent\" != \"$2\" ]; then
  rest=\"$parent\"
  while [ -n \"$rest\" ]; do
    part=\"${rest%%/*}\"
    cur=\"${cur%/}/$part\"
    [ -L \"$cur\" ] && exit 18
    [ -d \"$cur\" ] || exit 2
    if [ \"$rest\" = \"$part\" ]; then break; fi
    rest=\"${rest#*/}\"
  done
fi
target=\"${cur%/}/${2##*/}\"
[ ! -e \"$target\" ] && [ ! -L \"$target\" ] || exit 17
mkdir -- \"$target\"";

/// POSIX `/bin/sh` script (`$1` = worktree root, `$2` = relative path inside root)
/// that verifies no ancestor component inside `$1` is a symlink (exit 18) and
/// removes `$target` (removing a final symlink itself with `rm -f`, never
/// dereferencing it). Exit codes: 2 not found, 18 symlink ancestor, 22 invalid path.
pub const CONTAINED_DELETE_SCRIPT: &str = "\
case \"$2\" in ''|/*|*/|..|../*|*/..|*/../*) exit 22;; esac
[ -d \"$1\" ] || exit 2
cur=\"$1\"
parent=\"${2%/*}\"
if [ \"$parent\" != \"$2\" ]; then
  rest=\"$parent\"
  while [ -n \"$rest\" ]; do
    part=\"${rest%%/*}\"
    cur=\"${cur%/}/$part\"
    [ -L \"$cur\" ] && exit 18
    [ -d \"$cur\" ] || exit 2
    if [ \"$rest\" = \"$part\" ]; then break; fi
    rest=\"${rest#*/}\"
  done
fi
target=\"${cur%/}/${2##*/}\"
[ -e \"$target\" ] || [ -L \"$target\" ] || exit 2
if [ -L \"$target\" ]; then
  rm -f -- \"$target\"
else
  rm -rf -- \"$target\"
fi";

/// Python 3 descriptor-relative reader (`argv[1]` = worktree root, `argv[2]` =
/// relative path inside root, `argv[3]` = max bytes) anchored at an opened
/// worktree directory descriptor (`O_DIRECTORY | O_CLOEXEC`). Walks every
/// intermediate directory with `O_DIRECTORY | O_NOFOLLOW` and opens the final
/// component with `O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`, checks
/// `fstat` (`S_ISREG` and `st_size <= limit`) on the opened descriptor, and
/// reads at most `limit + 1` bytes.
///
/// Exit codes:
/// - 0: ok (raw file bytes on stdout)
/// - 2: not found (`ENOENT`)
/// - 13: permission denied (`EACCES` / `EPERM`)
/// - 18: symlink encountered (`ELOOP`)
/// - 21: non-regular file or non-directory ancestor (`ENOTDIR` / `!S_ISREG`)
/// - 22: invalid or escaping path
/// - 27: file exceeds `max_bytes` (`EFBIG`)
pub const CONTAINED_READ_PYTHON: &str = "\
import errno, os, stat, sys
root, rel, limit = sys.argv[1], sys.argv[2], int(sys.argv[3])
parts = rel.split('/')
if not rel or '\\x00' in rel or any(p in ('', '.', '..') for p in parts) or limit < 0:
    sys.exit(22)
O_DIR = os.O_RDONLY | getattr(os, 'O_DIRECTORY', 0) | getattr(os, 'O_CLOEXEC', 0)
O_NOF = getattr(os, 'O_NOFOLLOW', 0)
O_NB = getattr(os, 'O_NONBLOCK', 0)
O_CLO = getattr(os, 'O_CLOEXEC', 0)
def err_exit(e):
    if e.errno == errno.ENOENT:
        sys.exit(2)
    if e.errno in (errno.EACCES, errno.EPERM):
        sys.exit(13)
    if e.errno == errno.ELOOP:
        sys.exit(18)
    if e.errno == errno.ENOTDIR:
        sys.exit(21)
    sys.stderr.write(str(e))
    sys.exit(1)
try:
    cur = os.open(root, O_DIR)
except OSError as e:
    err_exit(e)
try:
    for part in parts[:-1]:
        try:
            nxt = os.open(part, O_DIR | O_NOF, dir_fd=cur)
        except OSError as e:
            if e.errno == errno.ENOTDIR:
                try:
                    if stat.S_ISLNK(os.lstat(part, dir_fd=cur).st_mode):
                        sys.exit(18)
                except OSError:
                    pass
            err_exit(e)
        os.close(cur)
        cur = nxt
        # __AFTER_DIR_OPEN__
    try:
        fd = os.open(parts[-1], os.O_RDONLY | O_NOF | O_NB | O_CLO, dir_fd=cur)
    except OSError as e:
        err_exit(e)
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            sys.exit(21)
        if st.st_size > limit:
            sys.exit(27)
        out = bytearray()
        while len(out) <= limit:
            chunk = os.read(fd, min(65536, limit + 1 - len(out)))
            if not chunk:
                break
            out.extend(chunk)
        if len(out) > limit:
            sys.exit(27)
        sys.stdout.buffer.write(out)
    finally:
        os.close(fd)
finally:
    os.close(cur)";

/// Variant of [`CONTAINED_READ_PYTHON`] that prefixes stdout with 4 ASCII octal
/// digits encoding `st_mode & 0o777` (e.g. `b"0600"` or `b"0755"`) followed by
/// the exact raw file bytes.
pub const CONTAINED_READ_WITH_MODE_PYTHON: &str = "\
import errno, os, stat, sys
root, rel, limit = sys.argv[1], sys.argv[2], int(sys.argv[3])
parts = rel.split('/')
if not rel or '\\x00' in rel or any(p in ('', '.', '..') for p in parts) or limit < 0:
    sys.exit(22)
O_DIR = os.O_RDONLY | getattr(os, 'O_DIRECTORY', 0) | getattr(os, 'O_CLOEXEC', 0)
O_NOF = getattr(os, 'O_NOFOLLOW', 0)
O_NB = getattr(os, 'O_NONBLOCK', 0)
O_CLO = getattr(os, 'O_CLOEXEC', 0)
def err_exit(e):
    if e.errno == errno.ENOENT:
        sys.exit(2)
    if e.errno in (errno.EACCES, errno.EPERM):
        sys.exit(13)
    if e.errno == errno.ELOOP:
        sys.exit(18)
    if e.errno == errno.ENOTDIR:
        sys.exit(21)
    sys.stderr.write(str(e))
    sys.exit(1)
try:
    cur = os.open(root, O_DIR)
except OSError as e:
    err_exit(e)
try:
    for part in parts[:-1]:
        try:
            nxt = os.open(part, O_DIR | O_NOF, dir_fd=cur)
        except OSError as e:
            if e.errno == errno.ENOTDIR:
                try:
                    if stat.S_ISLNK(os.lstat(part, dir_fd=cur).st_mode):
                        sys.exit(18)
                except OSError:
                    pass
            err_exit(e)
        os.close(cur)
        cur = nxt
    try:
        fd = os.open(parts[-1], os.O_RDONLY | O_NOF | O_NB | O_CLO, dir_fd=cur)
    except OSError as e:
        err_exit(e)
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            sys.exit(21)
        if st.st_size > limit:
            sys.exit(27)
        out = bytearray()
        while len(out) <= limit:
            chunk = os.read(fd, min(65536, limit + 1 - len(out)))
            if not chunk:
                break
            out.extend(chunk)
        if len(out) > limit:
            sys.exit(27)
        sys.stdout.buffer.write(f'{st.st_mode & 0o777:04o}'.encode('ascii'))
        sys.stdout.buffer.write(out)
    finally:
        os.close(fd)
finally:
    os.close(cur)";

/// Symlink-safe, worktree-contained `fchmod` of a regular file (`argv`:
/// `[root, rel_path, octal_mode]`). Refuses ancestor or final symlinks and
/// non-regular files.
pub const CONTAINED_CHMOD_PYTHON: &str = "\
import errno, os, stat, sys
root, rel, mode_str = sys.argv[1], sys.argv[2], sys.argv[3]
parts = rel.split('/')
if not rel or '\\x00' in rel or any(p in ('', '.', '..') for p in parts):
    sys.exit(22)
try:
    mode = int(mode_str, 8)
except ValueError:
    sys.exit(22)
if mode < 0 or mode > 0o777:
    sys.exit(22)
O_DIR = os.O_RDONLY | getattr(os, 'O_DIRECTORY', 0) | getattr(os, 'O_CLOEXEC', 0)
O_NOF = getattr(os, 'O_NOFOLLOW', 0)
O_NB = getattr(os, 'O_NONBLOCK', 0)
O_CLO = getattr(os, 'O_CLOEXEC', 0)
def err_exit(e):
    if e.errno == errno.ENOENT:
        sys.exit(2)
    if e.errno in (errno.EACCES, errno.EPERM):
        sys.exit(13)
    if e.errno == errno.ELOOP:
        sys.exit(18)
    if e.errno == errno.ENOTDIR:
        sys.exit(21)
    sys.stderr.write(str(e))
    sys.exit(1)
try:
    cur = os.open(root, O_DIR)
except OSError as e:
    err_exit(e)
try:
    for part in parts[:-1]:
        try:
            nxt = os.open(part, O_DIR | O_NOF, dir_fd=cur)
        except OSError as e:
            if e.errno == errno.ENOTDIR:
                try:
                    if stat.S_ISLNK(os.lstat(part, dir_fd=cur).st_mode):
                        sys.exit(18)
                except OSError:
                    pass
            err_exit(e)
        os.close(cur)
        cur = nxt
    try:
        fd = os.open(parts[-1], os.O_RDONLY | O_NOF | O_NB | O_CLO, dir_fd=cur)
    except OSError as e:
        err_exit(e)
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            sys.exit(21)
        os.fchmod(fd, mode)
    finally:
        os.close(fd)
finally:
    os.close(cur)";

/// POSIX `/bin/sh` script (`$1` = file path, `$2` = expected `"<crc> <bytes>"`
/// or `""` when saving after acknowledging a conflict).
/// Exit codes:
/// - 0: safe to write
/// - 13: permission denied (read-only)
/// - 21: not a regular file
/// - 41: content checksum differs from expected (changed on disk), or file
///   reappeared while expected to be missing (`$2 == "MISSING"`)
/// - 44: file disappeared while expected to exist
/// - 45: target is a dangling symlink
pub const PRE_SAVE_CHECK_SCRIPT: &str = "\
if [ ! -e \"$1\" ]; then
  if [ -L \"$1\" ]; then exit 45; fi
  if [ -n \"$2\" ] && [ \"$2\" != \"MISSING\" ]; then exit 44; fi
  exit 0
fi
if [ \"$2\" = \"MISSING\" ]; then exit 41; fi
if [ ! -f \"$1\" ]; then exit 21; fi
if [ ! -w \"$1\" ]; then exit 13; fi
if [ -n \"$2\" ]; then
  actual=$(cksum < \"$1\" | awk '{print $1 \" \" $2}') || exit 1
  if [ \"$actual\" != \"$2\" ]; then exit 41; fi
fi";

/// Python 3 atomic no-replace file creator (`argv[1]` = destination path,
/// file bytes on stdin). Writes and `fsync`s a private sibling temp file,
/// then publishes it to `argv[1]` using `os.link` (atomic no-replace on POSIX)
/// and unlinks the temp file in `finally`. Never replaces an existing file or
/// symlink at `argv[1]`.
///
/// Exit codes:
/// - 0: created atomically
/// - 13: permission denied (`EACCES` / `EPERM`)
/// - 17: destination already exists (`EEXIST`)
/// - 45: destination is a dangling symbolic link
pub const CREATE_EXCLUSIVE_PYTHON: &str = "\
import errno, os, secrets, stat, sys
dest = sys.argv[1]
parent = os.path.dirname(dest) or '.'
base = os.path.basename(dest)
if not base or base in ('.', '..'):
    sys.exit(22)
data = sys.stdin.buffer.read()
try:
    st = os.lstat(dest)
    if stat.S_ISLNK(st.st_mode) and not os.path.exists(dest):
        sys.exit(45)
    sys.exit(17)
except OSError as e:
    if e.errno != errno.ENOENT:
        if e.errno in (errno.EACCES, errno.EPERM):
            sys.exit(13)
        sys.stderr.write(str(e))
        sys.exit(1)
tmp = os.path.join(parent, '.tempest-new-' + secrets.token_hex(8) + '.tmp')
fd = -1
created_tmp = False
try:
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, 'O_NOFOLLOW', 0) | getattr(os, 'O_CLOEXEC', 0), 0o600)
    created_tmp = True
    view = memoryview(data)
    written = 0
    while written < len(view):
        n = os.write(fd, view[written:])
        if n <= 0:
            raise OSError('short write')
        written += n
    os.fsync(fd)
    umask = os.umask(0)
    os.umask(umask)
    os.fchmod(fd, 0o666 & ~umask)
    os.close(fd)
    fd = -1
    # __BEFORE_PUBLISH__
    os.link(tmp, dest)
except OSError as e:
    if e.errno == errno.EEXIST:
        try:
            st = os.lstat(dest)
            if stat.S_ISLNK(st.st_mode) and not os.path.exists(dest):
                sys.exit(45)
        except OSError:
            pass
        sys.exit(17)
    if e.errno in (errno.EACCES, errno.EPERM):
        sys.exit(13)
    sys.stderr.write(str(e))
    sys.exit(1)
finally:
    if fd >= 0:
        try:
            os.close(fd)
        except OSError:
            pass
    if created_tmp:
        try:
            os.unlink(tmp)
        except OSError:
            pass";

/// POSIX `/bin/sh` script (`$1` = folder) that prints the folder's physical
/// path and the enclosing Git repository's top-level path, NUL-terminated.
pub const GIT_TOPLEVEL_SCRIPT: &str = "\
cd -- \"$1\" || exit 2
phys=$(pwd -P) || exit 2
top=$(git rev-parse --show-toplevel) || exit $?
printf '%s\\0%s\\0' \"$phys\" \"$top\"";

/// POSIX `/bin/sh` script (run with cwd = worktree) that lists files as
/// NUL-terminated relative paths for "Go to File".
pub const LIST_FILES_SCRIPT: &str = "\
if git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  git ls-files -z --cached --others --exclude-standard
else
  find . \\( -name node_modules -o -name .git -o -name .jj -o -name dist -o -name build \
    -o -name .next -o -name .cache -o -name .turbo -o -name coverage -o -name __pycache__ \
    -o -name .venv -o -name target -o -name .idea -o -name .vscode \\) -prune \
    -o -type f -print0
fi";

/// At most this many folders are asked of a host at a time; typing more of
/// the name narrows them.
pub const FOLDER_LIST_LIMIT: usize = 10;

/// POSIX `/bin/sh` script (`$1` = folder, `$2` = a pattern from
/// [`folder_glob`], `$3` = most to print, optional `$4` = `"1"` when the path
/// is Windows-only) that prints the names of the folders in it that match
/// (links to folders too), NUL-terminated, for the folder picker of Add a
/// Folder on a host, then a lone `/` record if there were more. Exit codes:
/// 2 not found, 3 not a folder, 4 not to be looked in (no permission to enter
/// or to read it), [`NOT_WINDOWS_PATH_EXIT`] (22) when `$4` is `"1"` and the
/// host does not run Windows.
pub const LIST_FOLDERS_SCRIPT: &str = "\
if [ \"${4-0}\" = 1 ]; then
  case $(uname -s) in MINGW*|MSYS*|CYGWIN*) ;; *) exit 22 ;; esac
fi
[ -e \"$1\" ] || exit 2
[ -d \"$1\" ] || exit 3
[ -r \"$1\" ] && [ -x \"$1\" ] || exit 4
cd -- \"$1\" 2>/dev/null || exit 4
set +f
IFS=
n=0
for f in $2; do
  [ \"$f\" = \".\" ] || [ \"$f\" = \"..\" ] && continue
  [ -d \"$f\" ] || continue
  if [ \"$n\" -ge \"$3\" ]; then printf '/\\0'; exit 0; fi
  printf '%s\\0' \"$f\"
  n=$((n + 1))
done
exit 0";

/// The shell pattern for [`LIST_FOLDERS_SCRIPT`] matching names that begin
/// with `fragment`: ASCII letters in either case, `*`, `?` and `[` as
/// themselves, other characters as typed (a backslash as any one character,
/// which [`matching_folders`] then narrows). With no `.` typed first,
/// hidden folders are left out, as the shell leaves them out of `*`.
pub fn folder_glob(fragment: &str) -> String {
    let mut glob = String::new();
    for c in fragment.chars() {
        match c {
            c if c.is_ascii_alphabetic() => {
                glob.push('[');
                glob.push(c.to_ascii_lowercase());
                glob.push(c.to_ascii_uppercase());
                glob.push(']');
            }
            '*' | '?' | '[' => {
                glob.push('[');
                glob.push(c);
                glob.push(']');
            }
            '\\' => glob.push('?'),
            c => glob.push(c),
        }
    }
    glob.push('*');
    glob
}

/// The names [`LIST_FOLDERS_SCRIPT`] printed, sorted without regard to case,
/// and whether there were more than it printed.
pub fn parse_folder_names(raw: &[u8]) -> (Vec<String>, bool) {
    let mut more = false;
    let mut names: Vec<String> = nul_records(raw)
        .filter_map(|slice| std::str::from_utf8(slice).ok())
        .filter(|name| {
            more |= *name == "/";
            !name.is_empty() && *name != "." && *name != ".." && !name.contains('/')
        })
        .map(str::to_owned)
        .collect();
    names.sort_by_key(|name| (name.to_lowercase(), name.clone()));
    names.dedup();
    (names, more)
}

/// What is typed in a folder field, split into the folder to list (never
/// ending in `/` unless it is a root) and the start of a name in it.
/// `None` for anything that is not an absolute path, or a network share
/// path that has not reached `//server/share/`.
pub fn folder_query(typed: &str) -> Option<(String, &str)> {
    if !is_full_path_there(typed) {
        return None;
    }
    let slash = typed.rfind('/')?;
    // A network share's root is `//server/share`: neither `//` nor `//server`
    // is a folder to list.
    if typed.starts_with("//") && !typed.starts_with("///") {
        let root = share_root(typed)?;
        if slash < root.len() {
            return None;
        }
    }
    Some((without_last_slash(&typed[..=slash]).to_owned(), &typed[slash + 1..]))
}

/// The folders of `names` that begin with `fragment`, case aside, with
/// exact-case matches first. Hidden folders only once a `.` is typed, as a
/// shell completes.
pub fn matching_folders<'a>(names: &'a [String], fragment: &str) -> Vec<&'a str> {
    // Character by character, so that a letter's lower case does not
    // depend on where in the word it is (a final sigma).
    let lower = |text: &str| text.chars().flat_map(char::to_lowercase).collect::<String>();
    let wanted = lower(fragment);
    let mut found: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|name| fragment.starts_with('.') || !name.starts_with('.'))
        .filter(|name| lower(name).starts_with(&wanted))
        .collect();
    found.sort_by_key(|name| !name.starts_with(fragment));
    found
}

/// The path a folder's name in `dir` makes, ending in `/` so that what is in
/// it is listed next.
pub fn folder_choice(dir: &str, name: &str) -> String {
    format!("{}/{name}/", dir.trim_end_matches('/'))
}

/// What Tab makes of `typed` given the folders in its folder: the one match
/// in full (ending in `/`), or as much as all the matches share (those in
/// the case typed, if any are). `None` when
/// that adds nothing.
pub fn complete_folder(typed: &str, names: &[String]) -> Option<String> {
    let (dir, fragment) = folder_query(typed)?;
    let mut found = matching_folders(names, fragment);
    // A match in the case typed is what was meant, where there is one.
    if found.iter().any(|name| name.starts_with(fragment)) {
        found.retain(|name| name.starts_with(fragment));
    }
    let completed = match found.as_slice() {
        [] => return None,
        [only] => folder_choice(&dir, only),
        [first, rest @ ..] => {
            let mut shared = first.to_string();
            for name in rest {
                let common = shared
                    .char_indices()
                    .zip(name.chars())
                    .find(|((_, a), b)| a != b)
                    .map_or(shared.len().min(name.len()), |((at, _), _)| at);
                shared.truncate(common);
            }
            if shared.chars().count() <= fragment.chars().count() {
                return None;
            }
            format!("{}/{shared}", dir.trim_end_matches('/'))
        }
    };
    (completed != typed).then_some(completed)
}

/// Iterate only complete NUL-terminated records from `raw`, ignoring any
/// trailing bytes not terminated by NUL (which could be a truncated name).
fn nul_records(raw: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut parts = raw.split(|&byte| byte == 0);
    // The final slice after the last NUL (or the entire slice if there is no
    // NUL) is either empty (normal) or an unterminated partial record; drop it.
    let _ = parts.next_back();
    parts.filter(|slice| !slice.is_empty())
}

/// Parse complete NUL-terminated UTF-8 paths (such as `git check-ignore -z`).
/// Non-UTF-8 or unterminated trailing records are skipped.
pub fn parse_nul_paths(raw: &[u8]) -> HashSet<String> {
    nul_records(raw)
        .filter_map(|slice| std::str::from_utf8(slice).ok())
        .map(|path| path.trim_start_matches("./").to_owned())
        .collect()
}

/// Parse complete NUL-terminated UTF-8 output of [`LIST_DIR_SCRIPT`] into
/// sorted [`DirEntry`] rows whose `full_path` is a host path under
/// `dir_host_path`. Non-UTF-8 entries and unterminated trailing records are
/// omitted so no row can alias another filename.
pub fn parse_remote_dir_listing(
    raw: &[u8],
    dir_host_path: &str,
    ignored: &HashSet<String>,
) -> Vec<DirEntry> {
    let mut entries = Vec::new();
    for record in nul_records(raw) {
        let Some(tab) = record.iter().position(|&byte| byte == b'\t') else {
            continue;
        };
        let kind = &record[..tab];
        let Ok(name) = std::str::from_utf8(&record[tab + 1..]) else {
            continue;
        };
        if name.is_empty() || name == "." || name == ".." {
            continue;
        }
        let is_symlink = kind == b"l";
        let is_directory = kind == b"d";
        let by_default = is_directory && DEFAULT_IGNORED_DIRS.contains(&name);
        let by_rule = ignored.contains(name);
        entries.push(DirEntry {
            full_path: join_host_path(dir_host_path, name),
            name: name.to_owned(),
            is_directory,
            is_symlink,
            is_ignored: by_default || by_rule,
        });
    }
    file_tree::sort_entries(&mut entries);
    entries
}

/// Parse complete NUL-terminated UTF-8 relative paths from [`LIST_FILES_SCRIPT`]
/// into a sorted list capped at `max_files`, skipping default ignored
/// directories and non-UTF-8 entries.
pub fn parse_remote_file_list(raw: &[u8], max_files: usize) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut files = Vec::new();
    for slice in nul_records(raw) {
        let Ok(text) = std::str::from_utf8(slice) else {
            continue;
        };
        let rel = text.strip_prefix("./").unwrap_or(text);
        if rel.is_empty()
            || rel.starts_with('/')
            || rel.split('/').any(|part| DEFAULT_IGNORED_DIRS.contains(&part) || part == "..")
        {
            continue;
        }
        if seen.insert(rel.to_owned()) {
            files.push(rel.to_owned());
        }
    }
    files.sort();
    files.truncate(max_files);
    files
}

/// The name to give a machine reached by `target` (`me@build.example.com:2222`
/// becomes `build-example-com`), in the letters herdr-core allows a name
/// (a-z, 0-9, `-` and `_`, at most 32) and never shaped like a terminal's
/// address (`t7`), which it would be taken for.
pub fn machine_name_for(target: &str) -> String {
    let host = target.rsplit_once('@').map_or(target, |(_, host)| host);
    let host = host.split_once(':').map_or(host, |(host, _)| host);
    let name: String = host
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' { c.to_ascii_lowercase() } else { '-' })
        .collect();
    let name: String = name.trim_matches('-').chars().take(32).collect();
    let name = name.trim_matches('-').to_owned();
    let like_a_terminal = name.strip_prefix('t').is_some_and(|rest| {
        let digits = rest.trim_end_matches(|c: char| c.is_ascii_lowercase());
        !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
    });
    match name.as_str() {
        "" => "host".to_owned(),
        _ if like_a_terminal => format!("host-{name}"),
        _ => name,
    }
}

/// `name`, or `name-2`, `name-3`… if it is among `taken`, kept within
/// the length a name may have.
pub fn free_machine_name(name: &str, taken: &[String]) -> String {
    let mut candidate = name.to_owned();
    let mut number = 2;
    while taken.contains(&candidate) {
        let suffix = format!("-{number}");
        let stem: String = name.chars().take(32 - suffix.len()).collect();
        candidate = format!("{stem}{suffix}");
        number += 1;
    }
    candidate
}

/// A name ssh can be given as a destination and that is safe to pass as
/// an argument: no leading dash (it would be read as an option) and no
/// whitespace or control characters.
pub fn is_valid_ssh_destination(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !name.starts_with('-')
        && !name.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// The longest sidebar display title kept for a host folder, matching
/// `worktree_titles::MAX_TITLE_CHARS`.
const MAX_TITLE_CHARS: usize = 80;

/// Normalize a host folder display title: one line, no control characters,
/// runs of whitespace collapsed to one space, capped at [`MAX_TITLE_CHARS`].
fn clean_title(title: &str) -> Option<String> {
    let words: Vec<&str> = title
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
        .collect();
    let joined = words.join(" ");
    let cut: String = joined.chars().take(MAX_TITLE_CHARS).collect();
    let cut = cut.trim_end().to_owned();
    (!cut.is_empty()).then_some(cut)
}

/// A folder on another machine that the user works in: a worktree whose
/// terminals and agents run there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostFolder {
    /// herdr-core's name for the machine.
    pub machine: String,
    /// Absolute path there.
    pub path: String,
    /// What the sidebar calls it by default (its folder name).
    pub name: String,
    /// What the user calls it here, if anything.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The repository there that this is a working copy of: the path of
    /// its main checkout on that machine (this folder's own path when it
    /// is the main checkout). None for a plain folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// The branch it had out when the machine was last asked, for the
    /// sidebar while the machine is out of reach.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

impl HostFolder {
    /// Its worktree path. Stored folders always have one.
    pub fn worktree_path(&self) -> String {
        host_path(&self.machine, &self.path).unwrap_or_default()
    }

    /// What to call it in the sidebar.
    pub fn label(&self) -> &str {
        self.title.as_deref().map(str::trim).filter(|text| !text.is_empty()).unwrap_or(&self.name)
    }

    /// Whether this is the main checkout of its repository, which is
    /// never removed from the machine by Tempest, by the path the repository
    /// is kept under. [`HostFolders::is_main_checkout`] also knows it by the
    /// path git gives it.
    pub fn is_main_checkout(&self) -> bool {
        self.repo.as_deref() == Some(self.path.as_str())
    }
}

/// A repository on another machine: its main checkout, whose worktrees
/// are folders with [`HostFolder::repo`] naming it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostRepo {
    /// herdr-core's name for the machine.
    pub machine: String,
    /// Absolute path of the main checkout there.
    pub path: String,
    /// What the sidebar calls it.
    pub name: String,
    /// The repository on this Mac that it is the same project as (its
    /// path here), so that its worktrees are listed with that
    /// repository's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_repo: Option<String>,
    /// Where it was cloned from, as the machine's git says (`origin`), when it
    /// was last known to be the same project as `local_repo`, if linked. Not
    /// the address, which can hold that machine's token. Tempest saved that up
    /// to 0.55, as `origin`: see [`HostFolders::load_to_keep`].
    #[serde(default, rename = "remoteId", skip_serializing_if = "Option::is_none")]
    pub origin: Option<RemoteId>,
    /// Whether Tempest made the clone, rather than being shown one that
    /// was there. As of when its remote was last looked at
    /// ([`HostFolders::saw_remote`]): another can have been put there since.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub managed: bool,
}

/// A working copy a machine's git lists for a repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedHostWorktree {
    /// Absolute path there.
    pub path: String,
    /// The branch it has out; none when detached.
    pub branch: Option<String>,
}

/// A machine's git's answer to which working copies a repository has. It
/// is used some time after it was given, when others may have been made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostListing {
    /// Just before git was asked.
    pub asked: Instant,
    /// Once it had answered.
    pub answered: Instant,
    pub worktrees: Vec<ListedHostWorktree>,
    /// Those git lists of which the machine did not tell in time whether they are
    /// another repository's by now. They are not to be taken for this one's, nor
    /// for gone: what is kept of them stays as it is.
    pub unsure: Vec<ListedHostWorktree>,
    /// The main checkout, when git lists no worktree by the path it was asked
    /// about: that path goes through a link, and git resolves links.
    pub moved: Option<MovedMain>,
    /// Where kept folders lead that the machine was asked about, as a folder above
    /// a worktree can have been moved and a link left in its place
    /// ([`crate::host_worktrees::note_links`]). Of the others,
    /// [`HostFolders::linked`] tells what was last known.
    pub linked: Vec<LinkedFolder>,
}

/// Where a kept folder leads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkedFolder {
    /// The path the folder is kept under.
    pub kept: String,
    /// The same with links resolved, as git lists worktrees. None when it leads
    /// nowhere, or may not be looked into.
    pub path: Option<String>,
}

/// The main checkout of a repository that is kept under another path than the
/// one git gives it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MovedMain {
    /// The path the repository is kept under, which git was asked about.
    pub kept: String,
    /// The path git lists the main checkout by.
    pub path: String,
    /// Whether the first is known not to lead to the second, but to another of
    /// the worktrees, or to a folder in one.
    pub leads_elsewhere: bool,
}

impl HostListing {
    /// In place of a listing that a machine could not give once a worktree was
    /// made and prepared: that one alone, which is there since `made`. Its
    /// branch is not known as of `prepared`, whatever was listed before: the
    /// prepare script may have checked out another. For
    /// [`HostFolders::add_listed`] only, as the others are not gone.
    pub fn of_one_made(path: &str, made: Instant, prepared: Instant) -> HostListing {
        let worktree = ListedHostWorktree { path: path.to_owned(), branch: None };
        HostListing {
            asked: prepared,
            answered: made,
            worktrees: vec![worktree],
            unsure: Vec::new(),
            moved: None,
            linked: Vec::new(),
        }
    }

    /// Whether git lists a worktree at `path`, also if the machine did not tell
    /// whose it is by now.
    fn has(&self, path: &str) -> bool {
        self.worktrees.iter().chain(&self.unsure).any(|worktree| worktree.path == path)
    }

    /// Take the worktree at `path` for this repository's, as Tempest just made it.
    pub fn is_known(&mut self, path: &str) {
        if let Some(at) = self.unsure.iter().position(|worktree| worktree.path == path) {
            self.worktrees.push(self.unsure.remove(at));
        }
    }

    /// Where git lists the main checkout of the repository kept under
    /// `repo_path`, if that is another path: the clone was moved, and a link
    /// left in its place.
    pub fn moved_main(&self, repo_path: &str) -> Option<&str> {
        let moved = self.moved.as_ref().filter(|moved| moved.kept == repo_path)?;
        Some(moved.path.as_str())
    }

    /// The path git has for the main checkout of the repository kept under
    /// `repo_path`.
    pub fn main_of<'a>(&'a self, repo_path: &'a str) -> &'a str {
        self.moved_main(repo_path).unwrap_or(repo_path)
    }

    /// The path a listed worktree of the repository kept under `repo_path` is
    /// kept by: the main checkout by the path the repository is kept under,
    /// even when git lists it by where a link leads. Also when the machine
    /// could not say where it leads, or there would be a second folder for the
    /// main checkout. Not when it is known to lead elsewhere.
    pub fn kept_path<'a>(&self, repo_path: &'a str, listed: &'a str) -> &'a str {
        let moved = self.moved.as_ref().filter(|moved| moved.kept == repo_path);
        match moved.filter(|moved| !moved.leads_elsewhere && moved.path == listed) {
            Some(_) => repo_path,
            None => listed,
        }
    }
}

/// Whether the folder kept under `path` leads to the worktree that `listing` has
/// as `listed`, by that listing or, if the machine was not asked about it, by
/// what was `known`. Not to the main checkout: see [`MovedMain`].
fn leads_to(
    known: &HashMap<String, String>,
    machine: &str,
    repo_path: &str,
    listing: &HostListing,
    path: &str,
    listed: &str,
) -> bool {
    if path == listed || listed == listing.main_of(repo_path) {
        return false;
    }
    match listing.linked.iter().find(|link| link.kept == path) {
        Some(link) => link.path.as_deref() == Some(listed),
        // It is a worktree of its own by now, not a link to that one.
        None if listing.has(path) => false,
        None => {
            let there = host_path(machine, path).and_then(|path| known.get(&path));
            there.is_some() && there == host_path(machine, listed).as_ref()
        }
    }
}

/// What [`HostFolders::sync_worktrees`] made of a listing, by worktree path.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncedWorktrees {
    /// No longer there, and forgotten.
    pub gone: Vec<String>,
    /// Not listed, but kept until git, asked again, does not list them
    /// either.
    pub in_doubt: Vec<String>,
    /// Listed, but kept as worktrees of other repositories, which stay as they
    /// are: each with the path of the repository it is kept for. Git goes on
    /// listing a locked worktree whose folder is gone, so only what is at the
    /// path tells whose it is ([`crate::host_worktrees::list_again`]).
    pub contested: Vec<(String, String)>,
    /// Whether anything kept is different now.
    pub changed: bool,
}

/// Which machine a host's name led to when folders or repositories were kept
/// for it: a SHA-256 digest of how it is reached (never the raw SSH target or
/// `via` command, which could embed credentials) and its core's permanent id.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostMachineIdentity {
    #[serde(default)]
    pub target_digest: String,
    #[serde(default)]
    pub id: String,
}

impl HostMachineIdentity {
    /// Digest a machine's `target` so `hosts.json` never stores a plaintext
    /// `via` command or connection string that may contain credentials.
    pub fn digest_target(target: &str) -> String {
        hex::encode(Sha256::digest(target.trim().as_bytes()))
    }

    /// Whether `target` and `id` name the same machine. A machine that gave no
    /// core id (`id` empty) is never known to match. When only a legacy target
    /// was recorded (`self.id` empty), matching requires that same target.
    pub fn matches(&self, target: &str, id: &str) -> bool {
        let target = target.trim();
        !self.target_digest.is_empty()
            && !target.is_empty()
            && !id.is_empty()
            && self.target_digest == Self::digest_target(target)
            && (self.id.is_empty() || self.id == id)
    }

    /// Whether `target` and `id` are known to be a different machine than this
    /// one (either the target differs, or both ids are known and differ).
    pub fn differs_from(&self, target: &str, id: &str) -> bool {
        if self.target_digest.is_empty() {
            return false;
        }
        let target = target.trim();
        (!target.is_empty() && self.target_digest != Self::digest_target(target))
            || (!self.id.is_empty() && !id.is_empty() && self.id != id)
    }
}

/// Per-host preferences stored in `hosts.json` (never secrets or passwords).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HostSettings {
    /// Which machine this host's name led to when folders or repositories were
    /// kept for it, so another machine later given the same name is never sent
    /// those saved paths.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_identity: Option<HostMachineIdentity>,
    /// Whether Keychain environment variables configured in Settings -> Environment
    /// are forwarded to coding agents launched on this host. Always defaults to
    /// `false` so no secret leaves this Mac without explicit per-host consent.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub forward_keys: bool,
    /// Whether a new worktree may be started on this host instead of this
    /// Mac when the Mac is busy. Off until the user says so: it clones the
    /// repository there with that machine's own access.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub takes_work: bool,
    /// Exact herdr-core `Machine.target` (SSH destination) approved when
    /// `forward_keys` was enabled, so replacing a machine registration under
    /// the same name with a different target never inherits the old grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forward_keys_target: Option<String>,
    /// When `true`, coding agents running in worktrees on this host cannot
    /// automatically open TCP port forwards (the user can still forward ports
    /// manually). Defaults to `false` (agents may forward unprivileged loopback
    /// ports on their own host).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disable_agent_port_forwards: bool,
    /// This host's own limits for when it counts as busy, each one set
    /// replacing the one in `config.json`'s `placement`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<crate::placement::PlacementConfig>,
    /// Whether this Mac's ssh-agent is forwarded to the host while it is
    /// connected, so git there can use the keys here. Off until the user
    /// says so: while it is on, anyone with root on the host can use them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub forward_agent: bool,
    /// The exact `Machine.target` approved with `forward_agent`, as with
    /// `forward_keys_target`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forward_agent_target: Option<String>,
    /// Where programs on the host reach the forwarded agent, worked out
    /// from the host's `$HOME` when forwarding was turned on, so that a
    /// terminal started before the forward is up is given it too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forward_agent_socket: Option<String>,
}

/// The folders on other machines, kept in `hosts.json` beside the settings.
/// The machines themselves are herdr-core's to remember.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HostFolders {
    pub folders: Vec<HostFolder>,
    /// The repositories on other machines whose worktrees are among the
    /// folders.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repos: Vec<HostRepo>,
    /// What tells this installation's terminals on a host from those of
    /// another Tempest that logs in to the same account: it names the
    /// herdr-core session used there. Made when the first host is added.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// Per-machine choices, keyed by herdr-core's machine name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub host_settings: BTreeMap<String, HostSettings>,
    /// When a machine's git last answered with each worktree, by worktree
    /// path. Not saved: any answer is newer than what was read from disk.
    #[serde(skip)]
    pub seen: HashMap<String, Instant>,
    /// When the answer that each worktree follows was asked for, by worktree
    /// path, or when the user took it out of the sidebar. An answer asked for
    /// no later does not change it. Those that are no longer kept stay in it, or
    /// such an answer would list one that was taken out again. Not saved, as
    /// `seen` is not.
    #[serde(skip)]
    pub as_of: HashMap<String, Instant>,
    /// The same for the list of all worktrees of each repository, by the
    /// worktree path of its main checkout. An older answer of that repository
    /// does not list what was not in it.
    #[serde(skip)]
    pub synced: HashMap<String, Instant>,
    /// Where git last said the main checkout of each repository is, when that
    /// is not the path it is kept under, which goes through a link.
    /// By the worktree path of the main checkout. Not saved: it is listed
    /// again at every start.
    #[serde(skip)]
    pub moved_mains: HashMap<String, String>,
    /// Where kept folders were last found to lead, when that is another path:
    /// both as worktree paths. For what a listing does not tell
    /// ([`HostListing::linked`]). Not saved, as `moved_mains` is not.
    #[serde(skip)]
    pub linked: HashMap<String, String>,
}

fn file(paths: &Paths) -> PathBuf {
    paths.root().join("hosts.json")
}

impl HostFolders {
    /// Read the file. Missing or unreadable, there are none.
    pub fn load(paths: &Paths) -> HostFolders {
        Self::read(paths).map(|(folders, _)| folders).unwrap_or_default()
    }

    /// [`Self::load`] for the app as it starts, before anything else saves the
    /// file: only the app writes it. The addresses of remotes that Tempest
    /// saved up to 0.55 are taken out of the file, as they can hold a token.
    pub fn load_to_keep(paths: &Paths) -> HostFolders {
        let Some((folders, has_addresses)) = Self::read(paths) else {
            return HostFolders::default();
        };
        if has_addresses && let Err(error) = folders.save(paths) {
            eprintln!("tempest: could not take the remotes' addresses out of hosts.json: {error}");
        }
        folders
    }

    /// What the file holds, and whether addresses of remotes are in it.
    fn read(paths: &Paths) -> Option<(HostFolders, bool)> {
        let mut saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(file(paths)).ok()?).ok()?;
        let mut has_addresses = false;
        let repos = saved.get_mut("repos").and_then(|repos| repos.as_array_mut());
        for repo in repos.into_iter().flatten().filter_map(|repo| repo.as_object_mut()) {
            if let Some(serde_json::Value::String(origin)) = repo.remove("origin") {
                has_addresses = true;
                repo.insert("remoteId".to_owned(), serde_json::json!(RemoteId::of_clone(&origin)));
            } else if repo.get("remoteId").is_some_and(|id| id == "") {
                // Builds between 0.55.1 and the next release saved this for any
                // path on the machine, so it does not say which one it was.
                repo.remove("remoteId");
            }
        }
        let settings = saved.get_mut("hostSettings").and_then(|s| s.as_object_mut());
        for entry in settings.into_iter().flatten().filter_map(|(_, v)| v.as_object_mut()) {
            if let Some(identity) = entry.get_mut("machineIdentity").and_then(|i| i.as_object_mut())
                && let Some(serde_json::Value::String(target)) = identity.remove("target")
            {
                has_addresses = true;
                let trimmed = target.trim();
                if !trimmed.is_empty() && identity.get("targetDigest").is_none() {
                    identity.insert(
                        "targetDigest".to_owned(),
                        serde_json::json!(HostMachineIdentity::digest_target(trimmed)),
                    );
                }
            }
        }
        let mut folders: HostFolders = serde_json::from_value(saved).ok()?;
        folders.folders.retain(|folder| host_path(&folder.machine, &folder.path).is_some());
        folders.repos.retain(|repo| host_path(&repo.machine, &repo.path).is_some());
        // A worktree whose repository is no longer kept is a plain folder.
        let repos = folders.repos.clone();
        for folder in &mut folders.folders {
            folder.title = folder.title.as_deref().and_then(clean_title);
            let kept = folder.repo.as_ref().is_some_and(|path| {
                repos.iter().any(|repo| repo.machine == folder.machine && repo.path == *path)
            });
            if !kept {
                folder.repo = None;
            }
        }
        folders.host_settings.retain(|machine, _| is_machine_name(machine));
        for settings in folders.host_settings.values_mut() {
            if settings
                .machine_identity
                .as_ref()
                .is_some_and(|identity| identity.target_digest.trim().is_empty())
            {
                settings.machine_identity = None;
            }
        }
        folders.host_settings.retain(|_, settings| *settings != HostSettings::default());
        Some((folders, has_addresses))
    }

    /// Write the file. Blocks: keep it off the main thread.
    pub fn save(&self, paths: &Paths) -> std::io::Result<()> {
        let text = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        write_atomic(&file(paths), text.as_bytes())
    }

    /// The herdr-core session this installation uses on hosts, making
    /// the id it is named after if there is none yet.
    pub fn remote_session(&mut self) -> String {
        let id = self
            .client_id
            .get_or_insert_with(|| uuid::Uuid::new_v4().simple().to_string()[..12].to_owned());
        format!("tempest-{id}")
    }

    /// Whether any folder or repository is currently kept for `machine`.
    pub fn has_saved_paths(&self, machine: &str) -> bool {
        self.folders.iter().any(|folder| folder.machine == machine)
            || self.repos.iter().any(|repo| repo.machine == machine)
    }

    /// Which machine `machine`'s saved folders and repositories were kept for,
    /// if recorded.
    pub fn machine_identity(&self, machine: &str) -> Option<&HostMachineIdentity> {
        self.host_settings.get(machine).and_then(|settings| settings.machine_identity.as_ref())
    }

    /// Record which machine `machine` leads to (`target` and non-empty `id`).
    /// Does not overwrite a different recorded identity while folders or
    /// repositories are still kept for `machine`. Returns whether anything
    /// changed.
    pub fn bind_machine(&mut self, machine: &str, target: &str, id: &str) -> bool {
        let target = target.trim();
        if !is_machine_name(machine) || target.is_empty() || id.is_empty() {
            return false;
        }
        let target_digest = HostMachineIdentity::digest_target(target);
        let next = HostMachineIdentity { target_digest: target_digest.clone(), id: id.to_owned() };
        if let Some(current) = self.machine_identity(machine) {
            if *current == next {
                return false;
            }
            let can_upgrade = current.id.is_empty() && current.target_digest == target_digest;
            if !can_upgrade && self.has_saved_paths(machine) {
                return false;
            }
        }
        self.host_settings.entry(machine.to_owned()).or_default().machine_identity = Some(next);
        true
    }

    /// Remember a legacy target-only identity for `machine` when folders or
    /// repositories are kept without a recorded identity yet (for example, when
    /// an older `hosts.json` had `forward_keys_target` or a prior machine
    /// target that differs from a new machine). Returns whether anything
    /// changed.
    pub fn record_legacy_target_if_unbound(&mut self, machine: &str, old_target: &str) -> bool {
        let old_target = old_target.trim();
        if !is_machine_name(machine)
            || old_target.is_empty()
            || !self.has_saved_paths(machine)
            || self.machine_identity(machine).is_some()
        {
            return false;
        }
        self.host_settings.entry(machine.to_owned()).or_default().machine_identity =
            Some(HostMachineIdentity {
                target_digest: HostMachineIdentity::digest_target(old_target),
                id: String::new(),
            });
        true
    }

    /// Whether a machine with `target` and `id` matches the identity recorded
    /// for `machine`'s saved paths (or no identity is recorded yet). Always
    /// returns `false` when `target` or `id` is empty.
    pub fn matches_saved_machine(&self, machine: &str, target: &str, id: &str) -> bool {
        if target.trim().is_empty() || id.is_empty() {
            return false;
        }
        match self.machine_identity(machine) {
            Some(saved) if self.has_saved_paths(machine) => saved.matches(target, id),
            _ => true,
        }
    }

    /// Whether `machine` still has saved folders or repositories that belong to
    /// a different machine than `(target, id)`.
    pub fn is_another_machine(&self, machine: &str, target: &str, id: &str) -> bool {
        self.has_saved_paths(machine)
            && self.machine_identity(machine).is_some_and(|saved| saved.differs_from(target, id))
    }

    /// Clear `machine`'s recorded identity once it has no saved folders or
    /// repositories left.
    fn clear_machine_identity_if_empty(&mut self, machine: &str) {
        if self.has_saved_paths(machine) {
            return;
        }
        if let Some(settings) = self.host_settings.get_mut(machine) {
            settings.machine_identity = None;
            if *settings == HostSettings::default() {
                self.host_settings.remove(machine);
            }
        }
    }

    /// Whether the user has explicitly opted in to sending Keychain agent
    /// environment variables to `machine` at its exact current SSH `target`.
    /// Defaults to `false`, and returns `false` if `machine` was re-registered
    /// with a different target (or if no target was bound).
    pub fn forward_keys_for(&self, machine: &str, target: &str) -> bool {
        if target.trim().is_empty() {
            return false;
        }
        self.host_settings.get(machine).is_some_and(|settings| {
            settings.forward_keys && settings.forward_keys_target.as_deref() == Some(target)
        })
    }

    /// Whether any Keychain forwarding grant is currently recorded for `machine`.
    pub fn forward_keys(&self, machine: &str) -> bool {
        self.host_settings
            .get(machine)
            .is_some_and(|settings| settings.forward_keys && settings.forward_keys_target.is_some())
    }

    /// Set whether Keychain agent environment variables may be sent to `machine`
    /// bound to `target`. Disabling clears both the flag and the bound target.
    pub fn set_forward_keys_for(&mut self, machine: &str, target: Option<&str>, forward: bool) {
        if !is_machine_name(machine) {
            return;
        }
        if forward {
            let Some(target) = target.map(str::trim).filter(|t| !t.is_empty()) else {
                return;
            };
            let entry = self.host_settings.entry(machine.to_owned()).or_default();
            entry.forward_keys = true;
            entry.forward_keys_target = Some(target.to_owned());
        } else if let Some(settings) = self.host_settings.get_mut(machine) {
            settings.forward_keys = false;
            settings.forward_keys_target = None;
            if *settings == HostSettings::default() {
                self.host_settings.remove(machine);
            }
        }
    }

    /// Convenience setter used by unit tests; binds to `machine` as target when
    /// enabling. Production callers should use [`Self::set_forward_keys_for`]
    /// with the live `Machine.target`.
    pub fn set_forward_keys(&mut self, machine: &str, forward: bool) {
        self.set_forward_keys_for(machine, forward.then_some(machine), forward);
    }

    /// Revoke any `forward_keys` grant on `machine` whose bound target differs
    /// from `current_target`. Returns `true` if a stale grant was revoked.
    pub fn revoke_forward_keys_if_target_changed(
        &mut self,
        machine: &str,
        current_target: &str,
    ) -> bool {
        let mismatch = self.host_settings.get(machine).is_some_and(|settings| {
            settings.forward_keys && settings.forward_keys_target.as_deref() != Some(current_target)
        });
        if mismatch {
            self.set_forward_keys_for(machine, None, false);
        }
        mismatch
    }

    /// Whether this Mac's ssh-agent may be forwarded to `machine` at its
    /// exact current SSH `target`.
    pub fn forward_agent_for(&self, machine: &str, target: &str) -> bool {
        self.forward_agent_socket_for(machine, target).is_some()
    }

    /// Where programs on `machine` reach this Mac's agent, when it may be
    /// forwarded there at its exact current SSH `target`.
    pub fn forward_agent_socket_for(&self, machine: &str, target: &str) -> Option<&str> {
        if target.trim().is_empty() {
            return None;
        }
        let settings = self.host_settings.get(machine)?;
        (settings.forward_agent && settings.forward_agent_target.as_deref() == Some(target))
            .then_some(settings.forward_agent_socket.as_deref())
            .flatten()
            .filter(|socket| crate::port_forward::agent::is_socket_path(socket))
    }

    /// Allow forwarding this Mac's ssh-agent to `machine`, bound to
    /// `target`, with programs there reaching it at `socket`; or, with
    /// `None`, stop it (clearing the target and the socket too).
    pub fn set_forward_agent_for(&mut self, machine: &str, grant: Option<(&str, &str)>) {
        if !is_machine_name(machine) {
            return;
        }
        match grant {
            Some((target, socket)) => {
                let target = target.trim();
                if target.is_empty() || !crate::port_forward::agent::is_socket_path(socket) {
                    return;
                }
                let entry = self.host_settings.entry(machine.to_owned()).or_default();
                entry.forward_agent = true;
                entry.forward_agent_target = Some(target.to_owned());
                entry.forward_agent_socket = Some(socket.to_owned());
            }
            None => {
                if let Some(settings) = self.host_settings.get_mut(machine) {
                    settings.forward_agent = false;
                    settings.forward_agent_target = None;
                    settings.forward_agent_socket = None;
                    if *settings == HostSettings::default() {
                        self.host_settings.remove(machine);
                    }
                }
            }
        }
    }

    /// Stop forwarding the ssh-agent to `machine` if it was allowed for
    /// another SSH target. Returns `true` if it was.
    pub fn revoke_forward_agent_if_target_changed(
        &mut self,
        machine: &str,
        current_target: &str,
    ) -> bool {
        let mismatch = self.host_settings.get(machine).is_some_and(|settings| {
            settings.forward_agent
                && settings.forward_agent_target.as_deref() != Some(current_target)
        });
        if mismatch {
            self.set_forward_agent_for(machine, None);
        }
        mismatch
    }

    /// Add a folder, named after its last part. Returns its worktree
    /// path; none if the machine's name or the path cannot be used. One
    /// already there is not added twice.
    pub fn add(&mut self, machine: &str, path: &str) -> Option<String> {
        let trimmed = without_last_slash(path);
        let worktree = host_path(machine, trimmed)?;
        if !self.folders.iter().any(|folder| folder.worktree_path() == worktree) {
            let name = trimmed.rsplit('/').find(|part| !part.is_empty()).unwrap_or("/").to_owned();
            self.folders.push(HostFolder {
                machine: machine.to_owned(),
                path: trimmed.to_owned(),
                name,
                title: None,
                repo: None,
                branch: None,
            });
        }
        Some(worktree)
    }

    /// Whether new worktrees may be sent to `machine` when this Mac is busy.
    pub fn takes_work(&self, machine: &str) -> bool {
        self.host_settings.get(machine).is_some_and(|settings| settings.takes_work)
    }

    pub fn set_takes_work(&mut self, machine: &str, takes: bool) {
        if !is_machine_name(machine) {
            return;
        }
        if takes {
            self.host_settings.entry(machine.to_owned()).or_default().takes_work = true;
        } else if let Some(settings) = self.host_settings.get_mut(machine) {
            settings.takes_work = false;
            if *settings == HostSettings::default() {
                self.host_settings.remove(machine);
            }
        }
    }

    /// The limits this host has of its own, if any.
    pub fn placement(&self, machine: &str) -> Option<&crate::placement::PlacementConfig> {
        self.host_settings.get(machine).and_then(|settings| settings.placement.as_ref())
    }

    /// Set the limits this host has of its own; empty ones are dropped.
    pub fn set_placement(&mut self, machine: &str, own: crate::placement::PlacementConfig) {
        if !is_machine_name(machine) {
            return;
        }
        if own.is_empty() {
            if let Some(settings) = self.host_settings.get_mut(machine) {
                settings.placement = None;
                if *settings == HostSettings::default() {
                    self.host_settings.remove(machine);
                }
            }
        } else {
            self.host_settings.entry(machine.to_owned()).or_default().placement = Some(own);
        }
    }

    /// The repository kept on `machine` for the one at `local_repo` here:
    /// one linked to it, or failing that one whose remote is `origin`.
    pub fn repo_for(
        &self,
        machine: &str,
        local_repo: &str,
        origin: Option<&str>,
    ) -> Option<&HostRepo> {
        self.repos_for(machine, local_repo, origin).first().copied()
    }

    /// Every repository kept on `machine` for the one at `local_repo` here,
    /// in the order [`Self::repo_for`] prefers them: those linked to it, then
    /// the others whose remote is `origin`, those for which that is certain
    /// first ([`RemoteId::may_be`]; `host_worktrees::clone_to_use` asks the rest).
    /// A host can keep more than one clone of a repository.
    pub fn repos_for(
        &self,
        machine: &str,
        local_repo: &str,
        origin: Option<&str>,
    ) -> Vec<&HostRepo> {
        let is_linked = |repo: &HostRepo| repo.local_repo.as_deref() == Some(local_repo);
        let origin = origin.and_then(RemoteId::of);
        let on_machine = || self.repos.iter().filter(|repo| repo.machine == machine);
        let linked = on_machine().filter(|repo| is_linked(repo));
        let has_origin = |repo: &HostRepo, is_certain: bool| {
            repo.origin.as_ref().zip(origin.as_ref()).is_some_and(|(on_record, origin)| {
                on_record.may_be(origin) && (on_record == origin) == is_certain
            })
        };
        let by_origin = [true, false].into_iter().flat_map(|is_certain| {
            on_machine().filter(move |repo| !is_linked(repo) && has_origin(repo, is_certain))
        });
        linked.chain(by_origin).collect()
    }

    /// Whether coding agents running in worktrees on `machine` may start TCP
    /// port forwards automatically (loopback targets and unprivileged ports
    /// only). Defaults to `true`.
    pub fn allows_agent_port_forwards(&self, machine: &str) -> bool {
        !self
            .host_settings
            .get(machine)
            .is_some_and(|settings| settings.disable_agent_port_forwards)
    }

    pub fn set_allow_agent_port_forwards(&mut self, machine: &str, allow: bool) {
        if !is_machine_name(machine) {
            return;
        }
        if !allow {
            self.host_settings.entry(machine.to_owned()).or_default().disable_agent_port_forwards =
                true;
        } else if let Some(settings) = self.host_settings.get_mut(machine) {
            settings.disable_agent_port_forwards = false;
            if *settings == HostSettings::default() {
                self.host_settings.remove(machine);
            }
        }
    }

    /// Keep a repository on a machine, by its main checkout. One already
    /// kept is updated: it keeps its name, and its link to a repository
    /// here unless a new one is given. Without one, a linked repository keeps
    /// the remote on record too: another project can have been put at its path,
    /// and tickets for the repository here must not go there.
    ///
    /// One that is not `managed` was only not made just now, and stays as it
    /// is on record unless its `origin` is another. Where the remote was looked
    /// at and `origin` does not say so, call [`Self::saw_remote`] first.
    pub fn add_repo(&mut self, repo: HostRepo) -> Option<&HostRepo> {
        host_path(&repo.machine, &repo.path)?;
        if repo.origin.is_some() {
            self.saw_remote(&repo.machine, &repo.path, repo.origin.as_ref());
        }
        let at = self
            .repos
            .iter()
            .position(|kept| kept.machine == repo.machine && kept.path == repo.path);
        let at = match at {
            Some(at) => {
                let kept = &mut self.repos[at];
                if repo.local_repo.is_some() || kept.local_repo.is_none() {
                    kept.origin = repo.origin.or(kept.origin.take());
                }
                kept.local_repo = repo.local_repo.or(kept.local_repo.take());
                kept.managed |= repo.managed;
                at
            }
            None => {
                self.repos.push(repo);
                self.repos.len() - 1
            }
        };
        self.repos.get(at)
    }

    /// Link a repository kept on a machine, that is linked to none, to the one
    /// at `local_repo` here. It comes after those that are linked already
    /// ([`Self::repos_for`]). Returns whether it was.
    pub fn link_repo(&mut self, machine: &str, path: &str, local_repo: &str) -> bool {
        let at = self.repos.iter().position(|kept| {
            kept.machine == machine && kept.path == path && kept.local_repo.is_none()
        });
        let Some(at) = at else {
            return false;
        };
        let kept = self.repos.remove(at);
        self.repos.push(HostRepo { local_repo: Some(local_repo.to_owned()), ..kept });
        true
    }

    /// Have a repository's clone at `path` come before the others on its machine
    /// ([`Self::repos_for`]): it was made as none of them could be used.
    pub fn prefer_repo(&mut self, machine: &str, path: &str) {
        let at = self.repos.iter().position(|repo| repo.machine == machine && repo.path == path);
        if let Some(at) = at {
            self.repos[..=at].rotate_right(1);
        }
    }

    /// Take note of the remote a clone was found to have, none if it has none
    /// it can be known by. When that is not the one on record, the clone is not
    /// the one Tempest made any more: the user has put another project at its
    /// path, or made it one. The remote on record stays.
    pub fn saw_remote(&mut self, machine: &str, path: &str, now: Option<&RemoteId>) {
        let kept = self.repos.iter_mut().find(|kept| kept.machine == machine && kept.path == path);
        if let Some(kept) = kept
            && let Some(on_record) = &kept.origin
            && !now.is_some_and(|now| on_record.may_be(now))
        {
            kept.managed = false;
        }
    }

    /// The repository a folder is a working copy of.
    pub fn repo_of(&self, worktree_path: &str) -> Option<&HostRepo> {
        let folder = self.find(worktree_path)?;
        let repo = folder.repo.as_deref()?;
        self.repo_at(&folder.machine, repo)
    }

    pub fn repo_at(&self, machine: &str, path: &str) -> Option<&HostRepo> {
        self.repos.iter().find(|repo| repo.machine == machine && repo.path == path)
    }

    /// The repositories on other machines that are the same project as
    /// the one at `local_repo` here.
    pub fn repos_linked_to<'a>(
        &'a self,
        local_repo: &'a str,
    ) -> impl Iterator<Item = &'a HostRepo> {
        self.repos.iter().filter(move |repo| repo.local_repo.as_deref() == Some(local_repo))
    }

    /// The working copies of a repository on a machine, its main checkout
    /// first.
    pub fn worktrees_of<'a>(&'a self, repo: &'a HostRepo) -> Vec<&'a HostFolder> {
        let mut found: Vec<&HostFolder> = self
            .folders
            .iter()
            .filter(|folder| {
                folder.machine == repo.machine && folder.repo.as_deref() == Some(&repo.path)
            })
            .collect();
        found.sort_by_key(|folder| !self.is_main_checkout(folder));
        found
    }

    /// Whether a folder is the main checkout of its repository, by the path
    /// the repository is kept under or by the one git gave it, when that is
    /// another. One kept by git's path can be from before Tempest told the two
    /// apart.
    pub fn is_main_checkout(&self, folder: &HostFolder) -> bool {
        if folder.is_main_checkout() {
            return true;
        }
        let main = folder.repo.as_deref().and_then(|repo| host_path(&folder.machine, repo));
        let moved = main.and_then(|main| self.moved_mains.get(&main));
        moved.is_some_and(|moved| *moved == folder.path)
    }

    /// Make the folders kept for a repository those its machine's git
    /// lists: new ones are added, ones no longer there are forgotten, and
    /// branches are brought up to date.
    ///
    /// A listing is used some time after git gave it, and by then a worktree
    /// can have been made where another was deleted. So one that is not listed
    /// is forgotten only if it is in `said_gone`: it was known to be gone
    /// before this listing was asked for, because an earlier one did not have
    /// it, or git had just deleted it for Tempest. The others are in doubt: ask
    /// again ([`crate::host_worktrees::list_again`]), with those as `said_gone`.
    ///
    /// This listing does not tell whether another repository has one at such a
    /// path by now. If so, give it the worktree first ([`Self::hand_over`]),
    /// which is then not this repository's to forget. Nor does it take over one
    /// that is kept for another repository: that is `contested`.
    ///
    /// One that git has answered with since this listing was asked for is not
    /// even in doubt. If it is gone after all, the next listing says so.
    /// What an older listing does not change is said at [`Self::add_listed`].
    pub fn sync_worktrees(
        &mut self,
        machine: &str,
        repo_path: &str,
        listing: &HostListing,
        said_gone: &[String],
    ) -> SyncedWorktrees {
        let mut synced = SyncedWorktrees::default();
        let main = host_path(machine, repo_path);
        let Some(main) = main.filter(|_| self.repo_at(machine, repo_path).is_some()) else {
            return synced;
        };
        let (seen, linked) = (&mut self.seen, &self.linked);
        let leads_to =
            |path: &str, listed: &str| leads_to(linked, machine, repo_path, listing, path, listed);
        // The main checkout of a clone that was moved is listed by where the
        // link left in its place leads. It is there by both paths. By the path
        // the repository is kept under it is there whatever git lists, as git
        // answered there. A worktree is there as well by a path that leads to it.
        let listed = |path: &str| {
            path == repo_path
                || listing.worktrees.iter().chain(&listing.unsure).any(|worktree| {
                    worktree.path == path
                        || listing.kept_path(repo_path, &worktree.path) == path
                        || leads_to(path, &worktree.path)
                })
        };
        self.folders.retain(|folder| {
            let ours = folder.machine == machine && folder.repo.as_deref() == Some(repo_path);
            if !ours || listed(&folder.path) {
                return true;
            }
            let path = folder.worktree_path();
            if seen.get(&path).is_some_and(|seen| *seen >= listing.asked) {
                return true;
            }
            if !said_gone.contains(&path) {
                synced.in_doubt.push(path);
                return true;
            }
            seen.remove(&path);
            synced.gone.push(path);
            false
        });
        for path in &synced.gone {
            self.linked.remove(path);
        }
        let contested = &mut synced.contested;
        synced.changed = self.use_listed(machine, repo_path, listing, Some(contested));
        synced.changed |= !synced.gone.is_empty();
        // This alone says that those are gone, not `as_of`: another repository
        // can have one at the same path by now, which this list does not tell.
        let used = self.synced.entry(main).or_insert(listing.asked);
        *used = listing.asked.max(*used);
        synced
    }

    /// The path that the worktree of the repository kept under `repo_path`
    /// which git lists as `listed` is kept by, or will be once `listing` is
    /// used: [`HostListing::kept_path`], unless it already is by git's own. One
    /// that is kept by neither goes by a folder that leads to it through a link.
    pub fn kept_path_of<'a>(
        &'a self,
        machine: &str,
        repo_path: &'a str,
        listing: &'a HostListing,
        listed: &'a str,
    ) -> &'a str {
        let kept =
            |path: &str| self.folders.iter().find(|f| f.machine == machine && f.path == path);
        let kept_path = listing.kept_path(repo_path, listed);
        if kept(kept_path).is_some() {
            return kept_path;
        }
        if kept(listed).is_some() {
            return listed;
        }
        if kept_path != listed {
            return kept_path;
        }
        let first = self.leading_to(machine, repo_path, listing, listed);
        first.map_or(listed, |folder| folder.path.as_str())
    }

    /// The folder that a worktree git lists as `listed` is kept by when it is
    /// not kept by that path: one that leads there through a link. This
    /// repository's own first, then another's that it replaced, and a plain
    /// folder last. Not the main checkout of another.
    pub fn leading_to(
        &self,
        machine: &str,
        repo_path: &str,
        listing: &HostListing,
        listed: &str,
    ) -> Option<&HostFolder> {
        let leading = self.of_machine(machine).filter(|folder| {
            leads_to(&self.linked, machine, repo_path, listing, &folder.path, listed)
                && self.repo_at(machine, &folder.path).is_none()
        });
        leading.min_by_key(|folder| match folder.repo.as_deref() {
            Some(repo) if repo == repo_path => 0,
            Some(_) => 1,
            None => 2,
        })
    }

    fn of_machine<'a>(&'a self, machine: &str) -> impl Iterator<Item = &'a HostFolder> {
        self.folders.iter().filter(move |folder| folder.machine == machine)
    }

    /// Keep each worktree that a listing has, and to which a kept folder leads
    /// through a link, by one of the two paths, before the listing is used. By
    /// git's when `is_used` says that something goes by that worktree path
    /// already, such as an agent. Otherwise by the folder, also when a listing
    /// that did not tell of the link had it added by git's path.
    pub fn settle_linked(
        &mut self,
        machine: &str,
        repo_path: &str,
        listing: &HostListing,
        is_used: impl Fn(&str) -> bool,
    ) -> bool {
        let mut changed = false;
        for worktree in &listing.worktrees {
            let Some(by_git) = host_path(machine, &worktree.path) else {
                continue;
            };
            let Some(leading) = self.leading_to(machine, repo_path, listing, &worktree.path) else {
                continue;
            };
            let is_worktree = leading.repo.is_some();
            match (self.find(&by_git).is_some(), is_used(&by_git)) {
                (true, false) if is_worktree => {
                    self.folders.retain(|folder| folder.worktree_path() != by_git);
                    changed = true;
                }
                (false, true) => {
                    self.add(machine, &worktree.path);
                    changed = true;
                }
                _ => {}
            }
        }
        changed
    }

    /// The half of [`Self::sync_worktrees`] that forgets nothing, for where
    /// what is open in a worktree that is gone cannot be closed. It takes over
    /// worktrees that are kept for other repositories. Returns whether anything
    /// changed.
    ///
    /// Listings are not always used in the order they were asked for. Of two,
    /// the one asked for later says what branch and repository a worktree has,
    /// and whether one that is not kept is there. Not the one answered later:
    /// a sync that git is still at must not hold back a worktree that was just
    /// made, which is listed after that.
    ///
    /// A worktree is kept once. Another folder that leads to it through a link
    /// becomes a plain one: what is open there stays, and it is not deleted as if
    /// it were a second worktree.
    pub fn add_listed(&mut self, machine: &str, repo_path: &str, listing: &HostListing) -> bool {
        self.use_listed(machine, repo_path, listing, None)
    }

    /// The half of [`Self::sync_worktrees`] that forgets nothing and does not
    /// take over worktrees kept for other repositories, for callers that have
    /// already handed over the worktree they made ([`Self::hand_over`]).
    /// Another repository's worktree that also appears in `listing` — such as
    /// a locked worktree whose folder is gone, or one another concurrent move
    /// or pickup is handling — stays with its owner for that caller or the
    /// next regular sync to settle. Returns whether anything changed.
    pub fn add_listed_uncontested(
        &mut self,
        machine: &str,
        repo_path: &str,
        listing: &HostListing,
    ) -> bool {
        let mut contested = Vec::new();
        self.use_listed(machine, repo_path, listing, Some(&mut contested))
    }

    /// [`Self::add_listed`], which with `contested` puts the worktrees that are
    /// kept for other repositories there rather than take them over.
    fn use_listed(
        &mut self,
        machine: &str,
        repo_path: &str,
        listing: &HostListing,
        mut contested: Option<&mut Vec<(String, String)>>,
    ) -> bool {
        if self.repo_at(machine, repo_path).is_none() {
            return false;
        }
        let is_newer = |used: Option<&Instant>| used.is_some_and(|used| *used >= listing.asked);
        let main = host_path(machine, repo_path);
        let newer_synced = is_newer(main.as_ref().and_then(|main| self.synced.get(main)));
        let mut changed = false;
        // Only a listing that has the main checkout says where it is: not the
        // one made of a single new worktree, nor one older than that used last.
        if !newer_synced && let Some(main) = &main {
            // A change too: how a folder is shown and removed goes by it.
            if let Some(moved) = listing.moved_main(repo_path) {
                let before = self.moved_mains.insert(main.clone(), moved.to_owned());
                changed |= before.as_deref() != Some(moved);
            } else if listing.worktrees.iter().any(|worktree| worktree.path == repo_path) {
                changed |= self.moved_mains.remove(main).is_some();
            }
        }
        if !newer_synced {
            for link in &listing.linked {
                let there = link.path.as_ref().filter(|path| **path != link.kept);
                let there = there.and_then(|path| host_path(machine, path));
                match (host_path(machine, &link.kept), there) {
                    (Some(kept), Some(there)) => drop(self.linked.insert(kept, there)),
                    (Some(kept), None) => drop(self.linked.remove(&kept)),
                    (None, _) => {}
                }
            }
        }
        for worktree in &listing.worktrees {
            // Git can have an old record of a worktree by the path it had before,
            // which leads to where it lists it as well.
            let is_old_record = listing.linked.iter().any(|link| {
                link.kept == worktree.path
                    && link
                        .path
                        .as_ref()
                        .is_some_and(|there| *there != worktree.path && listing.has(there))
            });
            if is_old_record {
                continue;
            }
            // The main checkout of a clone that was moved is kept by the path
            // the repository is, not by where the link left there leads.
            // Nor is another worktree that is kept by a path leading to it.
            let kept_path = self.kept_path_of(machine, repo_path, listing, &worktree.path);
            let kept_path = kept_path.to_owned();
            let Some(path) = host_path(machine, &kept_path) else {
                continue;
            };
            // Only what this listing tells: what was known before can be outdated.
            for link in &listing.linked {
                if newer_synced
                    || link.kept == kept_path
                    || link.path.as_ref() != Some(&worktree.path)
                    || listing.main_of(repo_path) == worktree.path
                {
                    continue;
                }
                let second = host_path(machine, &link.kept).and_then(|path| self.find(&path));
                let second = second.filter(|folder| !folder.is_main_checkout());
                if let Some(owner) = second.and_then(|folder| folder.repo.clone()) {
                    // Another's is asked about first, as below.
                    if let Some(contested) = &mut contested
                        && owner != repo_path
                    {
                        contested.extend(host_path(machine, &link.kept).map(|path| (path, owner)));
                    } else {
                        let asked = listing.asked;
                        changed |= self.hand_over(machine, &owner, &link.kept, None, asked);
                    }
                }
            }
            let at = self
                .folders
                .iter()
                .position(|folder| folder.machine == machine && folder.path == kept_path);
            // One that is not kept as this repository's was not among its
            // worktrees any more by the time of that newer list.
            let owner = at.and_then(|at| self.folders[at].repo.clone());
            let is_ours = owner.as_deref() == Some(repo_path);
            let is_old = is_newer(self.as_of.get(&path)) || (!is_ours && newer_synced);
            if at.is_some() || !is_old {
                let seen = self.seen.entry(path.clone()).or_insert(listing.answered);
                *seen = listing.answered.max(*seen);
            }
            if is_old {
                continue;
            }
            if let (Some(contested), Some(owner), false) = (&mut contested, owner, is_ours) {
                contested.push((path, owner));
                continue;
            }
            self.as_of.insert(path, listing.asked);
            match at {
                Some(at) => {
                    let folder = &mut self.folders[at];
                    if folder.repo.as_deref() != Some(repo_path) || folder.branch != worktree.branch
                    {
                        folder.repo = Some(repo_path.to_owned());
                        folder.branch.clone_from(&worktree.branch);
                        changed = true;
                    }
                }
                None => {
                    let name = kept_path.rsplit('/').find(|part| !part.is_empty());
                    let name = name.unwrap_or("/").to_owned();
                    self.folders.push(HostFolder {
                        machine: machine.to_owned(),
                        path: kept_path.clone(),
                        name,
                        title: None,
                        repo: Some(repo_path.to_owned()),
                        branch: worktree.branch.clone(),
                    });
                    changed = true;
                }
            }
        }
        changed
    }

    /// Keep a worktree of the repository `from` for `to`, with the branch it has
    /// out, or as a plain folder, as one that was added by hand: by an answer
    /// that was asked for at `asked`, there is a working copy of that one at its
    /// path, or of a repository that cannot be kept as one. Returns whether it
    /// was `from`'s until now. As in [`Self::add_listed`], an older answer than
    /// the one it follows changes nothing.
    pub fn hand_over(
        &mut self,
        machine: &str,
        from: &str,
        path: &str,
        to: Option<(&str, Option<&str>)>,
        asked: Instant,
    ) -> bool {
        let folder = self.folders.iter_mut().find(|folder| {
            folder.machine == machine && folder.path == path && folder.repo.as_deref() == Some(from)
        });
        let Some(folder) = folder else {
            return false;
        };
        let path = folder.worktree_path();
        if self.as_of.get(&path).is_some_and(|used| *used >= asked) {
            return false;
        }
        folder.repo = to.map(|(repo, _)| repo.to_owned());
        folder.branch = to.and_then(|(_, branch)| branch).map(str::to_owned);
        self.as_of.insert(path, asked);
        true
    }

    /// Stop keeping a repository; its working copies leave with it.
    /// Returns their worktree paths. Nothing on the machine is touched.
    pub fn remove_repo(&mut self, machine: &str, repo_path: &str) -> Vec<String> {
        self.repos.retain(|repo| !(repo.machine == machine && repo.path == repo_path));
        let mut gone = Vec::new();
        self.folders.retain(|folder| {
            let ours = folder.machine == machine && folder.repo.as_deref() == Some(repo_path);
            if ours {
                gone.push(folder.worktree_path());
            }
            !ours
        });
        self.forget_seen();
        self.clear_machine_identity_if_empty(machine);
        gone
    }

    /// Forget when worktrees that are no longer kept were seen.
    fn forget_seen(&mut self) {
        let kept: HashSet<String> = self.folders.iter().map(HostFolder::worktree_path).collect();
        self.seen.retain(|path, _| kept.contains(path));
        self.linked.retain(|path, _| kept.contains(path));
    }

    /// Forget the link to a repository here, when that repository is
    /// removed from Tempest.
    pub fn unlink_local_repo(&mut self, local_repo: &str) -> bool {
        let mut changed = false;
        for repo in &mut self.repos {
            if repo.local_repo.as_deref() == Some(local_repo) {
                repo.local_repo = None;
                changed = true;
            }
        }
        changed
    }

    /// Forget one folder. An answer of its machine's git that was asked for
    /// before this does not list it again.
    pub fn remove(&mut self, worktree_path: &str) {
        let before = self.folders.len();
        self.folders.retain(|folder| folder.worktree_path() != worktree_path);
        // One that a listing took out can have been made again since.
        if self.folders.len() < before {
            let now = Instant::now();
            self.as_of.insert(worktree_path.to_owned(), now);
            // Nor by git's path, when it was kept by one that leads there.
            if let Some(there) = self.linked.remove(worktree_path)
                && self.find(&there).is_none()
            {
                self.as_of.insert(there, now);
            }
        }
        self.forget_seen();
        if let Some((machine, _)) = parse_host_path(worktree_path) {
            let machine = machine.to_owned();
            self.clear_machine_identity_if_empty(&machine);
        }
    }

    /// Keep a worktree again that was taken out to be deleted ([`Self::remove`])
    /// and is still there, by the path it was kept by and not git's, `by_git`:
    /// its issue goes by that one. Returns whether it was put back.
    pub fn put_back(&mut self, folder: HostFolder, by_git: &str) -> bool {
        let repo = folder.repo.as_deref();
        let is_kept = repo.is_some_and(|repo| self.repo_at(&folder.machine, repo).is_some());
        let path = folder.worktree_path();
        if !is_kept || self.find(&path).is_some() {
            return false;
        }
        if folder.path != by_git
            && let Some(there) = host_path(&folder.machine, by_git)
        {
            self.linked.insert(path, there);
        }
        self.folders.push(folder);
        true
    }

    /// Forget a machine's folders and per-host settings when the machine itself
    /// is forgotten, so a future machine reusing its name never inherits
    /// `forward_keys`.
    pub fn remove_machine(&mut self, machine: &str) {
        self.folders.retain(|folder| folder.machine != machine);
        self.repos.retain(|repo| repo.machine != machine);
        self.host_settings.remove(machine);
        self.forget_seen();
    }

    pub fn of<'a>(&'a self, machine: &'a str) -> impl Iterator<Item = &'a HostFolder> {
        self.folders.iter().filter(move |folder| folder.machine == machine)
    }

    /// The paths of the folders kept on `machine` that may be the one at `path`
    /// written in other capitals, `path` itself first. Which of them are is for
    /// the machine to say, so this rather takes one too many. Empty for paths
    /// that are neither on a drive nor on a share, whose capitals are not
    /// looked up on the host.
    pub fn alike(&self, machine: &str, path: &str) -> Vec<String> {
        let Some(same_kind) = [is_drive_path, is_share_path].into_iter().find(|is| is(path)) else {
            return Vec::new();
        };
        let (given, wanted) = (without_last_slash(path), names_in_capitals(path));
        let mut alike: Vec<String> = self
            .of(machine)
            .filter(|folder| same_kind(&folder.path) && names_in_capitals(&folder.path) == wanted)
            .map(|folder| folder.path.clone())
            .collect();
        alike.sort_by_key(|kept| kept != given);
        alike
    }

    pub fn find(&self, worktree_path: &str) -> Option<&HostFolder> {
        self.folders.iter().find(|folder| folder.worktree_path() == worktree_path)
    }

    pub fn find_mut(&mut self, worktree_path: &str) -> Option<&mut HostFolder> {
        self.folders.iter_mut().find(|folder| folder.worktree_path() == worktree_path)
    }

    /// Set a host folder's display title using the same normalization and
    /// length limit as local worktree titles. Returns whether the folder was
    /// found.
    pub fn set_title(&mut self, worktree_path: &str, title: &str) -> bool {
        let Some(folder) = self.find_mut(worktree_path) else {
            return false;
        };
        folder.title = clean_title(title);
        true
    }
}

/// The shell line that starts a program on another machine as the user
/// would start it there: through their login shell, so that its start-up
/// files have set `PATH` and whatever else they set. Programs installed
/// under the home directory (`~/.local/bin`, a version manager) are not
/// on the path a bare remote command gets.
///
/// The login shell may not be a POSIX one (fish reads quotes its own
/// way), so it is given only a fixed line that every shell reads alike;
/// the program and its arguments travel in a variable, and are read by
/// `/bin/sh`, for which they are quoted.
pub fn login_line(program: &str, arguments: &[String]) -> String {
    login_line_with_path(program, arguments, None)
}

/// Like [`login_line`], optionally prepending `prepend_path` (such as
/// `~/.local/share/tempest/bin`) to `PATH` *after* the user's login shell has
/// initialized its own `PATH`.
pub fn login_line_with_path(
    program: &str,
    arguments: &[String],
    prepend_path: Option<&str>,
) -> String {
    let command = std::iter::once(program)
        .chain(arguments.iter().map(String::as_str))
        .map(shell_quote)
        .collect::<Vec<_>>()
        .join(" ");
    let prefix = match prepend_path.filter(|dir| !dir.is_empty()) {
        Some(dir) => format!("PATH={}:\"$PATH\"; export PATH; ", shell_quote(dir)),
        None => String::new(),
    };
    let carried = shell_quote(&format!("unset TEMPEST_RUN; {prefix}exec {command}"));
    format!(
        "TEMPEST_RUN={carried}; export TEMPEST_RUN; exec \"${{SHELL:-/bin/sh}}\" -l -c 'exec /bin/sh -c \"$TEMPEST_RUN\"'"
    )
}

/// POSIX `/bin/sh` launcher (`$1` = `data_dir`, `$2` = `runtime_dir`,
/// `$3` = `bin_dir`, `$4` = `expected_version`) that starts the host user's
/// interactive shell and puts `$3` (`~/.local/share/tempest/bin`) first on
/// `PATH`.
///
/// For `bash`, `zsh`, `fish`, and POSIX shells (`sh`, `dash`, `ash`, `ksh`,
/// `mksh`, `yash`), `$3` is placed first on `PATH` *after* the shell's
/// start-up files run (since `/etc/profile`, `path_helper`, `~/.bash_profile`,
/// `~/.zshrc`, `config.fish`, etc. can overwrite `PATH`). For Bash 4+ (and
/// Bash 4+ invoked as `sh`), this runs a true login shell via `--noprofile -l
/// -i` and `ENV` (clearing POSIX mode for `bash` before sourcing login
/// profiles so `shopt -q login_shell`, `logout`, and `~/.bash_logout` all
/// work); older Bash (such as Apple's 3.2) falls back to `--rcfile ... -i`.
/// For `zsh`, a `.zshenv`-only shim immediately restores `ZDOTDIR` before
/// `/etc/zprofile`, `/etc/zshrc`, and `/etc/zlogin` run (so `HISTFILE`,
/// `.zcompdump`, and global configs use the real `ZDOTDIR`) and prepends
/// `$3` via a one-shot `precmd_functions` hook. Other shells prepend `$3` to
/// `PATH` before `exec`.
///
/// Verifies both `$3/tempest` and `$3/tempest-hook` still exist and report
/// `$4` (matching `Version::parse` normalization) before modifying `PATH`,
/// refuses colons in `$3`, and falls back cleanly if writing a private `0600`
/// start-up shim under `$2` fails (e.g. symlink, directory, or read-only
/// filesystem).
pub const HOST_SHELL_SCRIPT: &str = r#"data_dir=$1
runtime_dir=$2
bin_dir=$3
expected_ver=$4
shell=${SHELL:-/bin/sh}
name=${shell##*/}

has_version() {
  bin_path=$1
  want_prog=$2
  want_ver=$3
  [ -n "$want_ver" ] && [ -f "$bin_path" ] && [ -x "$bin_path" ] || return 1
  ver_line=$("$bin_path" --version 2>/dev/null | head -n 1 | tr '\r' ' ' || true)
  (
    set -f
    # shellcheck disable=SC2086
    set -- $ver_line
    got=${2:-}
    got=${got#v}
    got=${got%%+*}
    [ "${1:-}" = "$want_prog" ] && [ "$got" = "$want_ver" ]
  )
}

prepend_path() {
  case "$bin_dir" in ''|*:*) return 0 ;; esac
  if [ "${PATH:+set}" != set ] || [ "${PATH%%:*}" != "$bin_dir" ]; then
    PATH="$bin_dir${PATH:+:$PATH}"
    export PATH
  fi
}

case "$bin_dir" in
  ''|*:*)
    case "$name" in
      bash|zsh|fish|sh|dash|ash|ksh|mksh|yash) exec "$shell" -l ;;
      *) exec "$shell" ;;
    esac
    ;;
esac

if ! has_version "$bin_dir/tempest" tempest "$expected_ver" \
  || ! has_version "$bin_dir/tempest-hook" tempest-hook "$expected_ver"; then
  case "$name" in
    bash|zsh|fish|sh|dash|ash|ksh|mksh|yash) exec "$shell" -l ;;
    *) exec "$shell" ;;
  esac
fi

write_private() {
  target_dir=$1
  file_name=$2
  [ ! -L "$data_dir" ] && [ ! -L "$runtime_dir" ] && [ ! -L "$target_dir" ] || return 1
  (umask 077 && mkdir -p -- "$data_dir" "$runtime_dir" "$target_dir") || return 1
  [ ! -L "$data_dir" ] && [ ! -L "$runtime_dir" ] && [ ! -L "$target_dir" ] || return 1
  chmod -- 700 "$data_dir" "$runtime_dir" "$target_dir" || return 1
  [ ! -L "$target_dir/$file_name" ] || return 1
  if [ -e "$target_dir/$file_name" ] && [ ! -f "$target_dir/$file_name" ]; then
    return 1
  fi
  tmp="$target_dir/.tmp-$file_name-$$"
  [ ! -L "$tmp" ] || return 1
  rm -f -- "$tmp" 2>/dev/null || true
  if (umask 077 && set -C && cat > "$tmp"); then
    if chmod -- 600 "$tmp" && mv -f -- "$tmp" "$target_dir/$file_name" \
      && [ -f "$target_dir/$file_name" ] && [ ! -L "$target_dir/$file_name" ]; then
      return 0
    fi
    rm -f -- "$tmp" 2>/dev/null || true
  fi
  return 1
}

case "$name" in
  fish)
    TEMPEST_SHELL_BIN=$bin_dir
    export TEMPEST_SHELL_BIN
    exec "$shell" -l -i '--init-command=if test -n "$TEMPEST_SHELL_BIN"; if test (count $PATH) -eq 0; or test "$PATH[1]" != "$TEMPEST_SHELL_BIN"; set -gx PATH "$TEMPEST_SHELL_BIN" $PATH; end; end; set -e TEMPEST_SHELL_BIN'
    ;;
  bash)
    shim_dir="$runtime_dir/shell"
    bash_major=$("$shell" -c 'printf %s "${BASH_VERSINFO[0]:-0}"' 2>/dev/null || true)
    case "$bash_major" in
      [4-9]|[1-9][0-9]*)
        if write_private "$shim_dir" bash-login <<'__TEMPEST_BASH_LOGIN__'
builtin set +o posix
__tempest_bin=${TEMPEST_SHELL_BIN:-}
__tempest_orig_env=${TEMPEST_ORIG_ENV:-}
__tempest_had_env=${TEMPEST_HAD_ENV:-0}
builtin unset TEMPEST_SHELL_BIN TEMPEST_SH_ENV TEMPEST_ORIG_ENV TEMPEST_HAD_ENV
if [ "$__tempest_had_env" = 1 ]; then
  ENV=$__tempest_orig_env
  builtin export ENV
else
  builtin unset ENV
fi
[ -r /etc/profile ] && builtin . /etc/profile
if [ -n "${HOME:-}" ]; then
  if [ -r "$HOME/.bash_profile" ]; then
    builtin . "$HOME/.bash_profile"
  elif [ -r "$HOME/.bash_login" ]; then
    builtin . "$HOME/.bash_login"
  elif [ -r "$HOME/.profile" ]; then
    builtin . "$HOME/.profile"
  fi
fi
if [ -n "$__tempest_bin" ]; then
  if [ "${PATH:+set}" != set ] || [ "${PATH%%:*}" != "$__tempest_bin" ]; then
    PATH="$__tempest_bin${PATH:+:$PATH}"
    builtin export PATH
  fi
fi
builtin unset __tempest_bin __tempest_orig_env __tempest_had_env
__TEMPEST_BASH_LOGIN__
        then
          if [ -n "${ENV+x}" ]; then
            TEMPEST_ORIG_ENV=$ENV
            TEMPEST_HAD_ENV=1
            export TEMPEST_ORIG_ENV TEMPEST_HAD_ENV
          else
            unset TEMPEST_ORIG_ENV
            TEMPEST_HAD_ENV=0
            export TEMPEST_HAD_ENV
          fi
          TEMPEST_SHELL_BIN=$bin_dir
          TEMPEST_SH_ENV="$shim_dir/bash-login"
          ENV='${TEMPEST_SH_ENV}'
          export TEMPEST_SHELL_BIN TEMPEST_SH_ENV ENV
          exec "$shell" --posix --noprofile -l -i
        fi
        ;;
      *)
        if write_private "$shim_dir" bashrc <<'__TEMPEST_BASHRC__'
__tempest_bin=${TEMPEST_SHELL_BIN:-}
builtin unset TEMPEST_SHELL_BIN
[ -r /etc/profile ] && builtin . /etc/profile
if [ -n "${HOME:-}" ]; then
  if [ -r "$HOME/.bash_profile" ]; then
    builtin . "$HOME/.bash_profile"
  elif [ -r "$HOME/.bash_login" ]; then
    builtin . "$HOME/.bash_login"
  elif [ -r "$HOME/.profile" ]; then
    builtin . "$HOME/.profile"
  fi
fi
if [ -n "$__tempest_bin" ]; then
  if [ "${PATH:+set}" != set ] || [ "${PATH%%:*}" != "$__tempest_bin" ]; then
    PATH="$__tempest_bin${PATH:+:$PATH}"
    builtin export PATH
  fi
fi
builtin unset __tempest_bin
__TEMPEST_BASHRC__
        then
          TEMPEST_SHELL_BIN=$bin_dir
          export TEMPEST_SHELL_BIN
          exec "$shell" --rcfile "$shim_dir/bashrc" -i
        fi
        ;;
    esac
    prepend_path
    exec "$shell" -l
    ;;
  zsh)
    shim_dir="$runtime_dir/shell-zsh"
    unset TEMPEST_ZDOT_PROBE
    if write_private "$shim_dir" .zshenv <<'__TEMPEST_ZSHENV__'
if [[ -n "${TEMPEST_ZDOT_PROBE:-}" ]]; then
  builtin exit 79
fi
__tempest_zself=${TEMPEST_ZDOTDIR:-}
__tempest_bin=${TEMPEST_SHELL_BIN:-}
__tempest_pid=${TEMPEST_ZSH_PID:-}
if [[ "${TEMPEST_HAD_ZDOTDIR:-0}" = 1 ]]; then
  ZDOTDIR=$TEMPEST_ORIG_ZDOTDIR
  builtin export ZDOTDIR
else
  builtin unset ZDOTDIR
fi
builtin unset TEMPEST_ZDOTDIR TEMPEST_ORIG_ZDOTDIR TEMPEST_HAD_ZDOTDIR TEMPEST_SHELL_BIN TEMPEST_ZSH_PID TEMPEST_ZDOT_PROBE
__tempest_zfile="${ZDOTDIR:-$HOME}/.zshenv"
if [[ -r "$__tempest_zfile" && "$__tempest_zfile" != "$__tempest_zself/.zshenv" ]]; then
  builtin source "$__tempest_zfile"
fi
builtin unset __tempest_zfile __tempest_zself
if [[ "$$" = "$__tempest_pid" && -n "$__tempest_bin" ]]; then
  __tempest_apply_path() {
    builtin emulate -L zsh
    if [[ -n "${__tempest_bin:-}" ]]; then
      if [ "${PATH:+set}" != set ] || [ "${PATH%%:*}" != "$__tempest_bin" ]; then
        PATH="$__tempest_bin${PATH:+:$PATH}"
        builtin export PATH
      fi
    fi
  }
  __tempest_init_path() {
    builtin emulate -L zsh
    __tempest_apply_path
    precmd_functions=(${precmd_functions:#__tempest_init_path})
    builtin unfunction __tempest_init_path __tempest_apply_path __tempest_sched_path 2>/dev/null || true
    builtin unset __tempest_bin
  }
  __tempest_sched_path() {
    builtin emulate -L zsh
    if (( $+functions[__tempest_init_path] )); then
      if (( ${precmd_functions[(Ie)__tempest_init_path]} )); then
        __tempest_apply_path
      else
        __tempest_init_path
      fi
    fi
  }
  precmd_functions+=(__tempest_init_path)
  if builtin zmodload -i zsh/sched 2>/dev/null; then
    builtin sched +0 '(( $+functions[__tempest_sched_path] )) && __tempest_sched_path' 2>/dev/null
  fi
else
  builtin unset __tempest_bin
fi
builtin unset __tempest_pid
__TEMPEST_ZSHENV__
    then
      probe_rc=0
      TEMPEST_ZDOT_PROBE=1 ZDOTDIR="$shim_dir" "$shell" -c '' >/dev/null 2>&1 || probe_rc=$?
      if [ "$probe_rc" = 79 ]; then
        if [ -n "${ZDOTDIR+x}" ]; then
          TEMPEST_ORIG_ZDOTDIR=$ZDOTDIR
          TEMPEST_HAD_ZDOTDIR=1
          export TEMPEST_ORIG_ZDOTDIR TEMPEST_HAD_ZDOTDIR
        else
          unset TEMPEST_ORIG_ZDOTDIR
          TEMPEST_HAD_ZDOTDIR=0
          export TEMPEST_HAD_ZDOTDIR
        fi
        TEMPEST_ZDOTDIR=$shim_dir
        TEMPEST_SHELL_BIN=$bin_dir
        TEMPEST_ZSH_PID=$$
        ZDOTDIR=$shim_dir
        export TEMPEST_ZDOTDIR TEMPEST_SHELL_BIN TEMPEST_ZSH_PID ZDOTDIR
        exec "$shell" -l -i
      fi
    fi
    prepend_path
    exec "$shell" -l -i
    ;;
  sh|dash|ash|ksh|mksh|yash)
    shim_dir="$runtime_dir/shell"
    if write_private "$shim_dir" env <<'__TEMPEST_SH_ENV__'
if [ "${__tempest_sh_guard:-0}" = 1 ]; then
  return 0 2>/dev/null || exit 0
fi
__tempest_sh_guard=1
__tempest_bin=${TEMPEST_SHELL_BIN:-}
__tempest_orig_env=${TEMPEST_ORIG_ENV:-}
__tempest_had_env=${TEMPEST_HAD_ENV:-0}
__tempest_self=${TEMPEST_SH_ENV:-}
unset TEMPEST_SHELL_BIN TEMPEST_ORIG_ENV TEMPEST_HAD_ENV TEMPEST_SH_ENV
if [ "$__tempest_had_env" = 1 ]; then
  ENV=$__tempest_orig_env
  export ENV
else
  unset ENV
fi
[ -r /etc/profile ] && . /etc/profile
if [ -n "${HOME:-}" ] && [ -r "$HOME/.profile" ]; then
  . "$HOME/.profile"
fi
if [ -n "${ENV:-}" ]; then
  __tempest_env_file=
  if [ -r "$ENV" ]; then
    __tempest_env_file=$ENV
  else
    case "$ENV" in
      *[\"\`\\]*) ;;
      *\$*)
        __tempest_env_file=$(eval "printf '%s' \"$ENV\"" 2>/dev/null || true)
        ;;
    esac
  fi
  if [ -n "$__tempest_env_file" ] && [ -r "$__tempest_env_file" ] \
    && [ "$__tempest_env_file" != "$__tempest_self" ] \
    && [ "$__tempest_env_file" != '${TEMPEST_SH_ENV}' ]; then
    . "$__tempest_env_file"
  fi
  unset __tempest_env_file
fi
if [ -n "$__tempest_bin" ]; then
  if [ "${PATH:+set}" != set ] || [ "${PATH%%:*}" != "$__tempest_bin" ]; then
    PATH="$__tempest_bin${PATH:+:$PATH}"
    export PATH
  fi
fi
unset __tempest_bin __tempest_orig_env __tempest_had_env __tempest_self __tempest_sh_guard
__TEMPEST_SH_ENV__
    then
      if [ -n "${ENV+x}" ]; then
        TEMPEST_ORIG_ENV=$ENV
        TEMPEST_HAD_ENV=1
        export TEMPEST_ORIG_ENV TEMPEST_HAD_ENV
      else
        unset TEMPEST_ORIG_ENV
        TEMPEST_HAD_ENV=0
        export TEMPEST_HAD_ENV
      fi
      unset __tempest_sh_guard
      TEMPEST_SHELL_BIN=$bin_dir
      TEMPEST_SH_ENV="$shim_dir/env"
      ENV='${TEMPEST_SH_ENV}'
      export TEMPEST_SHELL_BIN TEMPEST_SH_ENV ENV
      sh_bash_major=$("$shell" -c 'printf %s "${BASH_VERSINFO[0]:-0}"' 2>/dev/null || true)
      case "$sh_bash_major" in
        [4-9]|[1-9][0-9]*) exec "$shell" --noprofile -l -i ;;
        *) exec "$shell" -i ;;
      esac
    fi
    prepend_path
    exec "$shell" -l
    ;;
  *)
    prepend_path
    exec "$shell"
    ;;
esac"#;

/// Build the `/bin/sh -c` argv for an interactive shell tab on a POSIX SSH host
/// with matching Tempest helpers installed, ensuring `paths.bin_dir()` is first
/// on `PATH` after start-up files run (for bash, zsh, fish, and POSIX shells).
/// Returns `None` when `paths.bin_dir()` contains `:` (which cannot be placed
/// intact on colon-delimited `PATH`) or `expected_version` is empty.
pub fn host_shell_command(paths: &HostHelperPaths, expected_version: &str) -> Option<Vec<String>> {
    let bin_dir = paths.bin_dir();
    if bin_dir.contains(':') || expected_version.is_empty() {
        return None;
    }
    let normalized = normalize_version(expected_version);
    Some(vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        HOST_SHELL_SCRIPT.to_owned(),
        "_".to_owned(),
        paths.data_dir(),
        paths.runtime_dir(),
        bin_dir,
        normalized,
    ])
}

/// Hook and MCP configuration prepared on a remote host for one agent launch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostAgentInjection {
    /// Directory containing `tempest` and `tempest-hook` on the host, prepended
    /// to `PATH` so tools and subshells can invoke `tempest` directly.
    pub bin_dir: Option<String>,
    /// Claude: path to the written `--settings` JSON on the host.
    pub claude_settings: Option<String>,
    /// Claude: path to the written `--mcp-config` JSON on the host.
    pub claude_mcp_config: Option<String>,
    /// Codex: inline TOML for `-c hooks=<value>` (already carrying trusted hashes).
    pub codex_hooks_toml: Option<String>,
    /// Codex: inline TOML for `-c mcp_servers.tempest=<value>`.
    pub codex_mcp_toml: Option<String>,
    /// Antigravity: private `--add-dir` directory containing `.agents/hooks.json`
    /// and `.agents/mcp_config.json`.
    pub antigravity_add_dir: Option<String>,
    /// Antigravity: path to a private `0600` `--settings` file on the host
    /// combining `trustedWorkspaces` and Tempest MCP `permissions.allow`
    /// (preserving any existing remote `permissions` without transferring
    /// remote settings off the host or putting rules in `argv`). Falls back to
    /// inline [`antigravity_remote_trust_settings`] when `None`.
    pub antigravity_settings: Option<String>,
    /// Pi: path to `pi-tempest-extension.ts` on the host.
    pub pi_extension: Option<String>,
    /// Pi: path to the extension with `/tempest:change-review` on the host.
    pub pi_review_extension: Option<String>,
    /// Mistral Vibe: private `--add-dir` directory containing
    /// `.vibe/plugins/tempest/` (hooks and MCP).
    pub vibe_add_dir: Option<String>,
}

/// Everything needed to assemble a remote agent command line.
#[derive(Clone, Debug, Default)]
pub struct HostAgentSpec<'a> {
    pub kind: &'a str,
    pub resume: bool,
    /// Validated session id (or remote Pi session file path) confirmed to exist
    /// on the host when `Some`.
    pub session_id: Option<&'a str>,
    pub plan_mode: bool,
    pub configured: &'a [String],
    pub folder: Option<&'a str>,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    pub prompt: Option<&'a str>,
    pub injection: Option<&'a HostAgentInjection>,
    /// When `Some`, wrap the harness launch inside `<omlx_binary> launch <kind> ... -- <args>`.
    pub omlx_binary: Option<&'a str>,
    pub omlx_config: Option<&'a crate::config::OmlxConfig>,
    pub omlx_args: &'a [String],
}

const OMLX_PROBE_BEGIN: &str = "TEMPEST_OMLX_BEGIN\n";
const OMLX_PROBE_END: &str = "\nTEMPEST_OMLX_END";

/// Read-only POSIX `/bin/sh` probe that prints the path to `omlx-cli` (or `omlx`)
/// on a remote host wrapped in sentinel markers, exiting non-zero when absent.
/// Run via [`remote_omlx_probe_argv`] so the user's login-shell `PATH` is searched.
pub const REMOTE_OMLX_PROBE_SCRIPT: &str = "\
for cmd in omlx-cli omlx; do \
  if found=$(command -v \"$cmd\" 2>/dev/null) && [ -n \"$found\" ] && [ -f \"$found\" ] && [ -x \"$found\" ]; then \
    printf '\\nTEMPEST_OMLX_BEGIN\\n%s\\nTEMPEST_OMLX_END\\n' \"$found\"; exit 0; \
  fi; \
done; \
for p in \
  \"${HOME:-}/.omlx/bin/omlx\" \
  \"/Applications/oMLX.app/Contents/MacOS/omlx-cli\" \
  \"${HOME:-}/Applications/oMLX.app/Contents/MacOS/omlx-cli\" \
  \"/opt/homebrew/bin/omlx-cli\" \
  \"/opt/homebrew/bin/omlx\" \
  \"/usr/local/bin/omlx-cli\" \
  \"/usr/local/bin/omlx\" \
  \"${HOME:-}/.local/bin/omlx-cli\" \
  \"${HOME:-}/.local/bin/omlx\"; do \
  if [ -n \"$p\" ] && [ -f \"$p\" ] && [ -x \"$p\" ]; then \
    printf '\\nTEMPEST_OMLX_BEGIN\\n%s\\nTEMPEST_OMLX_END\\n' \"$p\"; exit 0; \
  fi; \
done; \
exit 1";

/// Argv that runs [`REMOTE_OMLX_PROBE_SCRIPT`] inside the remote user's login
/// shell so custom `PATH` entries configured in their login profile match what
/// [`host_agent_command`] sees at launch time.
pub fn remote_omlx_probe_argv() -> Vec<String> {
    vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        login_line("/bin/sh", &["-c".to_owned(), REMOTE_OMLX_PROBE_SCRIPT.to_owned()]),
    ]
}

/// Extract the verified `omlx-cli` path emitted by [`REMOTE_OMLX_PROBE_SCRIPT`].
/// Checks the full marker-delimited slice (not just its first line) so a path
/// containing a literal newline or other control character is rejected rather
/// than silently truncated.
pub fn parse_remote_omlx_probe_output(stdout: &str) -> Option<String> {
    let after_begin = stdout
        .rsplit_once("\nTEMPEST_OMLX_BEGIN\n")
        .map(|(_, rest)| rest)
        .or_else(|| stdout.strip_prefix(OMLX_PROBE_BEGIN))?;
    let path = after_begin
        .split_once("\nTEMPEST_OMLX_END\n")
        .or_else(|| after_begin.strip_suffix(OMLX_PROBE_END).map(|p| (p, "")))?
        .0;
    if path.starts_with('/') && !path.chars().any(char::is_control) {
        Some(path.to_owned())
    } else {
        None
    }
}

/// The program that is the agent of a kind on an SSH host.
pub fn host_agent_program(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "claude" => "claude",
        "codex" => "codex",
        "pi" => "pi",
        "antigravity" => "agy",
        "vibe" => "vibe",
        _ => return None,
    })
}

/// What [`host_agent_probe_argv`] ends with when the agent is not there.
pub const NO_HOST_AGENT: i32 = 3;

/// Argv that asks an SSH host whether it has the agent of a kind, where
/// [`host_agent_command`] would find it: on its login shell's `PATH`, and in
/// `bin_dir` if a launch is given that one ([`HostAgentInjection::bin_dir`]).
/// Ends with 0 if so and with [`NO_HOST_AGENT`] if not; anything else is no
/// answer.
pub fn host_agent_probe_argv(kind: &str, bin_dir: Option<&str>) -> Option<Vec<String>> {
    let look = format!("command -v \"$1\" >/dev/null 2>&1 || exit {NO_HOST_AGENT}");
    let arguments = ["-c".to_owned(), look, "_".to_owned(), host_agent_program(kind)?.to_owned()];
    let line = login_line_with_path("/bin/sh", &arguments, bin_dir);
    Some(vec!["/bin/sh".to_owned(), "-c".to_owned(), line])
}

/// What an agent running on an SSH host is started with, after its own name:
/// optional hook/MCP injection, session resume, and options.
pub fn host_agent_arguments(spec: &HostAgentSpec<'_>) -> Option<Vec<String>> {
    let use_omlx = spec.omlx_binary.is_some();
    let valid_session = spec.session_id.and_then(|id| validate_remote_session_id(spec.kind, id));
    let mut arguments: Vec<String> = Vec::new();

    match spec.kind {
        "claude" => {
            match (valid_session.as_deref(), spec.resume) {
                (Some(id), true) => arguments.extend(["--resume".to_owned(), id.to_owned()]),
                (None, true) => arguments.push("-c".to_owned()),
                _ => {}
            }
            if let Some(inj) = spec.injection {
                if let Some(settings) = &inj.claude_settings {
                    arguments.extend(["--settings".to_owned(), settings.clone()]);
                }
                if let Some(mcp) = &inj.claude_mcp_config {
                    arguments.extend(["--mcp-config".to_owned(), mcp.clone()]);
                }
            }
            if spec.plan_mode {
                arguments.extend(["--permission-mode".to_owned(), "plan".to_owned()]);
            }
            arguments.extend(spec.configured.iter().cloned());
            if !use_omlx && let Some(model) = spec.model {
                arguments.extend(["--model".to_owned(), model.to_owned()]);
            }
            if let Some(effort) = spec.effort {
                arguments.extend(["--effort".to_owned(), effort.to_owned()]);
            }
            if let Some(prompt) = spec.prompt.filter(|p| !p.is_empty()) {
                arguments.extend(["--".to_owned(), prompt.to_owned()]);
            }
        }
        "codex" => {
            // Codex takes its `resume` subcommand first.
            match (valid_session.as_deref(), spec.resume) {
                (Some(id), _) => arguments.extend(["resume".to_owned(), id.to_owned()]),
                (None, true) => arguments.extend(["resume".to_owned(), "--last".to_owned()]),
                (None, false) => {}
            }
            if let Some(inj) = spec.injection {
                if let Some(mcp) = &inj.codex_mcp_toml {
                    arguments.extend([
                        "-c".to_owned(),
                        format!("mcp_servers.{}={mcp}", crate::agents::MCP_SERVER_NAME),
                    ]);
                }
                if let Some(hooks) = &inj.codex_hooks_toml {
                    arguments.extend(["-c".to_owned(), format!("hooks={hooks}")]);
                }
            }
            arguments.extend(spec.configured.iter().cloned());
            if !use_omlx && let Some(model) = spec.model {
                arguments.extend(["--model".to_owned(), model.to_owned()]);
            }
            if let Some(effort) = spec.effort {
                arguments.extend([
                    "-c".to_owned(),
                    format!("model_reasoning_effort={}", serde_json::Value::from(effort)),
                ]);
            }
            if let Some(prompt) = spec.prompt.filter(|p| !p.is_empty()) {
                arguments.extend(["--".to_owned(), prompt.to_owned()]);
            }
        }
        "antigravity" => {
            match (valid_session.as_deref(), spec.resume) {
                (Some(id), _) => arguments.extend(["--conversation".to_owned(), id.to_owned()]),
                (None, true) => arguments.push("--continue".to_owned()),
                (None, false) => {}
            }
            if let Some(inj) = spec.injection
                && let Some(dir) = &inj.antigravity_add_dir
            {
                arguments.extend(["--add-dir".to_owned(), dir.clone()]);
            }
            if !antigravity_args_override_settings(spec.configured) {
                let settings = spec
                    .injection
                    .and_then(|inj| inj.antigravity_settings.clone())
                    .or_else(|| spec.folder.and_then(antigravity_remote_trust_settings));
                if let Some(settings) = settings {
                    arguments.extend(["--settings".to_owned(), settings]);
                }
            }
            arguments.extend(spec.configured.iter().cloned());
            if let Some(model) = spec.model {
                arguments.extend(["--model".to_owned(), model.to_owned()]);
            }
            if let Some(effort) = spec.effort {
                arguments.extend(["--effort".to_owned(), effort.to_owned()]);
            }
            if let Some(prompt) = spec.prompt.filter(|p| !p.is_empty()) {
                arguments.extend(["--prompt-interactive".to_owned(), prompt.to_owned()]);
            }
        }
        "pi" => {
            if let Some(inj) = spec.injection {
                for ext in [&inj.pi_extension, &inj.pi_review_extension].into_iter().flatten() {
                    arguments.extend(["-e".to_owned(), ext.clone()]);
                }
            }
            match (valid_session.as_deref(), spec.resume) {
                (Some(file), _) => arguments.extend(["--session".to_owned(), file.to_owned()]),
                (None, true) => arguments.push("--continue".to_owned()),
                (None, false) => {}
            }
            if use_omlx {
                arguments.extend(crate::agents::strip_pi_model_args(spec.configured));
            } else {
                arguments.extend(spec.configured.iter().cloned());
            }
            if !use_omlx && let Some(model) = spec.model {
                arguments.extend(["--model".to_owned(), model.to_owned()]);
            }
            if let Some(effort) = spec.effort {
                arguments.extend(["--thinking".to_owned(), effort.to_owned()]);
            }
            if let Some(prompt) = spec.prompt.filter(|p| !p.is_empty()) {
                arguments.extend(["--".to_owned(), prompt.to_owned()]);
            }
        }
        "vibe" => {
            match (valid_session.as_deref(), spec.resume) {
                (Some(id), _) => arguments.extend(["--resume".to_owned(), id.to_owned()]),
                (None, true) => arguments.push("--continue".to_owned()),
                (None, false) => {}
            }
            if let Some(inj) = spec.injection
                && let Some(dir) = &inj.vibe_add_dir
            {
                arguments.extend(["--add-dir".to_owned(), dir.clone()]);
            }
            if !vibe_args_has_trust(spec.configured) {
                arguments.push("--trust".to_owned());
            }
            let (head, tail) = match spec.configured.iter().position(|a| a == "--") {
                Some(pos) => (&spec.configured[..pos], &spec.configured[pos..]),
                None => (spec.configured, &[][..]),
            };
            arguments.extend(head.iter().cloned());
            if !use_omlx && let Some(model) = spec.model {
                arguments.extend(["--model".to_owned(), model.to_owned()]);
            }
            if let Some(effort) = spec.effort {
                arguments.extend(["--thinking".to_owned(), effort.to_owned()]);
            }
            if !tail.is_empty() {
                arguments.extend(tail.iter().cloned());
                if let Some(prompt) = spec.prompt.filter(|p| !p.is_empty()) {
                    arguments.push(prompt.to_owned());
                }
            } else if let Some(prompt) = spec.prompt.filter(|p| !p.is_empty()) {
                arguments.extend(["--".to_owned(), prompt.to_owned()]);
            }
        }
        _ => return None,
    }
    Some(arguments)
}

/// Build the `/bin/sh -c <login_line>` argv for an agent running on an SSH host.
pub fn host_agent_command(spec: &HostAgentSpec<'_>) -> Option<Vec<String>> {
    if spec.omlx_binary.is_some() && !matches!(spec.kind, "claude" | "codex" | "pi" | "vibe") {
        return None;
    }
    let program = host_agent_program(spec.kind)?;
    let arguments = host_agent_arguments(spec)?;
    let prepend = spec.injection.and_then(|inj| inj.bin_dir.as_deref());
    let (launch_program, launch_args) = if let Some(omlx_bin) = spec.omlx_binary {
        let omlx_args = crate::agents::build_omlx_launch_args(
            spec.kind,
            &arguments,
            spec.model,
            spec.omlx_config,
            spec.omlx_args,
        )
        .ok()?;
        (omlx_bin, omlx_args)
    } else {
        (program, arguments)
    };
    Some(vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        login_line_with_path(launch_program, &launch_args, prepend),
    ])
}

/// The program and arguments that start an agent on another machine without
/// hooks, MCP server, or keys (used when host helpers are not installed).
pub fn agent_command(
    kind: &str,
    resume: bool,
    configured: &[String],
    folder: Option<&str>,
) -> Option<Vec<String>> {
    agent_command_with_prompt(kind, resume, configured, folder, None)
}

/// Same as [`agent_command`], with an optional initial prompt passed to the
/// agent on startup (matching [`crate::agents::AgentLauncher`]).
pub fn agent_command_with_prompt(
    kind: &str,
    resume: bool,
    configured: &[String],
    folder: Option<&str>,
    prompt: Option<&str>,
) -> Option<Vec<String>> {
    host_agent_command(&HostAgentSpec {
        kind,
        resume,
        configured,
        folder,
        prompt,
        ..Default::default()
    })
}

/// POSIX `/bin/sh` script (`$1` = dir, `$2` = filename) that ensures `$1`
/// exists as a non-symlink directory with mode `0700` (and its parent data dir
/// with mode `0700`) and atomically writes stdin to `$1/$2` with mode `0600`.
pub const REMOTE_WRITE_PRIVATE_FILE_SCRIPT: &str = "\
set -eu
dir=$1 name=$2
case \"$dir\" in /*) ;; *) exit 22;; esac
case \"$name\" in ''|*/*|*..*) exit 22;; esac
parent=$(dirname -- \"$dir\")
[ ! -L \"$parent\" ] || exit 18
[ ! -L \"$dir\" ] || exit 18
mkdir -p -- \"$dir\"
chmod 700 \"$parent\" \"$dir\"
[ ! -L \"$dir/$name\" ] || exit 18
tmp=\"$dir/.tmp-$name-$$\"
(umask 077 && cat > \"$tmp\")
chmod 600 \"$tmp\"
mv -f -- \"$tmp\" \"$dir/$name\"";

/// POSIX `/bin/sh` script (`$1` = raw_cwd, `$2` = canonical_cwd,
/// `$3` = hooks_json, `$4` = mcp_json) that securely allocates a private
/// `0700` directory directly inside sticky `/tmp` or `/var/tmp` via `mktemp -d`
/// (with no shared intermediate parent), verifies that both its spelling and
/// its canonical `pwd -P` path sort strictly after `$1` and `$2` in byte order,
/// writes `.agents/hooks.json` and `.agents/mcp_config.json` (`0600`), and
/// prints the canonical injection directory path to stdout.
pub const REMOTE_AGY_INJECT_SCRIPT: &str = r#"set -eu
raw_cwd=$1 canon_cwd=$2 hooks=$3 mcp=$4 plugin=${5:-} skill=${6:-}
chosen=''
for root in /tmp /var/tmp; do
  [ -d "$root" ] || continue
  dir=$(umask 077 && mktemp -d "$root/tempest-agy-XXXXXX") || continue
  chmod 700 "$dir"
  canon=$(cd -- "$dir" && pwd -P) || { rmdir -- "$dir" 2>/dev/null || true; continue; }
  if A="$dir" B="$canon" C="$raw_cwd" D="$canon_cwd" LC_ALL=C awk \
      'BEGIN { exit !(ENVIRON["A"] > ENVIRON["C"] && ENVIRON["A"] > ENVIRON["D"] && ENVIRON["B"] > ENVIRON["C"] && ENVIRON["B"] > ENVIRON["D"]) }'; then
    chosen=$canon
    break
  fi
  rmdir -- "$dir" 2>/dev/null || true
done
[ -n "$chosen" ] || exit 43
agents="$chosen/.agents"
if ! (
  umask 077
  mkdir -- "$agents"
  chmod 700 "$agents"
  printf '%s' "$hooks" > "$agents/hooks.json"
  printf '%s' "$mcp" > "$agents/mcp_config.json"
  chmod 600 "$agents/hooks.json" "$agents/mcp_config.json"
  if [ -n "$plugin" ] && [ -n "$skill" ]; then
    mkdir -p -- "$agents/plugins/tempest/skills/change-review"
    printf '%s' "$plugin" > "$agents/plugins/tempest/plugin.json"
    printf '%s' "$skill" > "$agents/plugins/tempest/skills/change-review/SKILL.md"
  fi
); then
  rm -rf -- "$chosen" 2>/dev/null || true
  exit 1
fi
printf '%s\n' "$chosen"
"#;

/// Python 3 script run on an SSH host to build Antigravity's private `0600`
/// `--settings` file entirely on the host. Reads only `permissions` from
/// `$HOME/.gemini/antigravity-cli/settings.json` (if present), adds Tempest's
/// MCP allow rule, prunes stale `agy-settings-*.json` snapshots older than 5
/// minutes, writes the caller-specified `agy-settings-<uuid>.json` (`0600`)
/// inside `runtime_dir`, and prints only that exact path so unrelated remote
/// settings never leave the host and permission rules never appear in `argv`.
pub const REMOTE_AGY_SETTINGS_PY: &str = r#"import json, os, secrets, stat, sys, time
user_path, runtime_dir, target_name, folder, rule = sys.argv[1:6]
if (
    not target_name.startswith("agy-settings-")
    or not target_name.endswith(".json")
    or "/" in target_name
    or "\\" in target_name
    or ".." in target_name
):
    sys.exit(1)
max_bytes = 256 * 1024
max_age_secs = 300
perms = {}
try:
    fd = os.open(user_path, os.O_RDONLY | os.O_NONBLOCK)
except FileNotFoundError:
    fd = None
except OSError:
    sys.exit(1)
if fd is not None:
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            sys.exit(1)
        chunks = []
        total = 0
        while True:
            chunk = os.read(fd, 65536)
            if not chunk:
                break
            total += len(chunk)
            if total > max_bytes:
                sys.exit(1)
            chunks.append(chunk)
        raw = b"".join(chunks).decode("utf-8").lstrip("\ufeff")
    except Exception:
        sys.exit(1)
    finally:
        os.close(fd)
    def reject_constant(_):
        raise ValueError("non-finite JSON constant")
    try:
        root = json.loads(raw, parse_constant=reject_constant)
    except Exception:
        sys.exit(1)
    if not isinstance(root, dict):
        sys.exit(1)
    existing = root.get("permissions")
    if existing is None:
        perms = {}
    elif isinstance(existing, dict):
        perms = dict(existing)
    else:
        sys.exit(1)
allow = perms.get("allow")
if allow is None:
    perms["allow"] = [rule]
elif isinstance(allow, list) and all(isinstance(item, str) for item in allow):
    if rule not in allow:
        allow = list(allow)
        allow.append(rule)
    perms["allow"] = allow
else:
    sys.exit(1)
out = {"permissions": perms}
if folder:
    out["trustedWorkspaces"] = [folder]
try:
    text = json.dumps(out, indent=2, allow_nan=False)
except (TypeError, ValueError):
    sys.exit(1)
os.makedirs(runtime_dir, mode=0o700, exist_ok=True)
os.chmod(runtime_dir, 0o700)
now = time.time()
try:
    for name in os.listdir(runtime_dir):
        is_snapshot = name.startswith("agy-settings-") and name.endswith(".json")
        is_staging = name.startswith(".agy-settings-") and name.endswith(".tmp")
        if not (is_snapshot or is_staging):
            continue
        candidate = os.path.join(runtime_dir, name)
        try:
            st = os.lstat(candidate)
            if stat.S_ISREG(st.st_mode) and (now - st.st_mtime) >= max_age_secs:
                os.unlink(candidate)
        except OSError:
            pass
except OSError:
    pass
target = os.path.join(runtime_dir, target_name)
tmp = os.path.join(runtime_dir, f".{target_name}.{secrets.token_hex(8)}.tmp")
fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
try:
    os.fchmod(fd, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as f:
        f.write(text)
        f.flush()
        os.fsync(f.fileno())
    os.replace(tmp, target)
except Exception:
    try:
        os.unlink(tmp)
    except OSError:
        pass
    sys.exit(1)
sys.stdout.write(target + "\n")
"#;

/// POSIX `/bin/sh` script (`$1` = dir) that prints its canonical physical path
/// (`pwd -P`), falling back to `$1`.
pub const REMOTE_CANONICAL_DIR_SCRIPT: &str = "\
if cd -- \"$1\" 2>/dev/null; then pwd -P; else printf '%s\\n' \"$1\"; fi";

/// POSIX `/bin/sh` script (`$1` = session_id, `$2` = claude_project_dir_name)
/// exiting 0 if the Claude session JSONL exists under `~/.claude/projects`.
pub const REMOTE_CLAUDE_SESSION_EXISTS_SCRIPT: &str = "\
id=$1 proj=$2
case \"$id\" in ''|*/*|.*|*..*) exit 1;; esac
base=\"${HOME}/.claude/projects\"
if [ -f \"$base/$proj/$id.jsonl\" ]; then exit 0; fi
for d in \"$base\"/*; do
  [ -f \"$d/$id.jsonl\" ] && exit 0
done
exit 1";

/// POSIX `/bin/sh` script (`$1` = session_id) exiting:
/// - `0` if a Codex session rollout file (`.jsonl` or `.jsonl.zst`) matching
///   `<id>` exists under `$CODEX_HOME/sessions` or `$CODEX_HOME/archived_sessions`
///   (defaulting to `~/.codex`),
/// - `1` ONLY if traversal succeeded without error and no matching rollout exists,
/// - `2` if any sessions directory or subtree could not be traversed/read
///   (so callers treat probe errors as transient rather than a confirmed miss).
pub const REMOTE_CODEX_SESSION_EXISTS_SCRIPT: &str = "\
id=$1
case \"$id\" in ''|*[!A-Za-z0-9_-]*) exit 1;; esac
codex_home=\"${CODEX_HOME:-${HOME}/.codex}\"
err=0
for root in \"$codex_home/sessions\" \"$codex_home/archived_sessions\"; do
  [ -e \"$root\" ] || continue
  if [ ! -d \"$root\" ] || [ ! -r \"$root\" ] || [ ! -x \"$root\" ]; then
    err=2
    continue
  fi
  if found=$(find \"$root\" -maxdepth 5 -type f \\( -name \"*-${id}.jsonl\" -o -name \"${id}.jsonl\" -o -name \"*-${id}.jsonl.zst\" -o -name \"${id}.jsonl.zst\" \\) -print 2>/dev/null); then
    if [ -n \"$found\" ]; then exit 0; fi
  else
    if [ -n \"$found\" ]; then exit 0; fi
    err=2
  fi
done
[ \"$err\" -eq 0 ] && exit 1
exit \"$err\"";

/// POSIX `/bin/sh` script (`$1` = conversation_id) exiting 0 if the Antigravity
/// conversation exists under `~/.gemini/antigravity-cli`.
pub const REMOTE_AGY_SESSION_EXISTS_SCRIPT: &str = "\
id=$1
case \"$id\" in ''|*/*|.*|*..*) exit 1;; esac
base=\"${HOME}/.gemini/antigravity-cli\"
[ -e \"$base/conversations/$id.db\" ] || [ -e \"$base/conversations/$id.pb\" ] || [ -e \"$base/brain/$id\" ]";

/// POSIX `/bin/sh` script (`$1` = session_id) exiting 0 if the Mistral Vibe
/// session exists under `$VIBE_HOME/logs/session` (or `~/.vibe/logs/session`).
pub const REMOTE_VIBE_SESSION_EXISTS_SCRIPT: &str = "\
id=$1
case \"$id\" in ''|*/*|.*|-*|*..*) exit 1;; esac
vibe_home=\"${VIBE_HOME:-${HOME}/.vibe}\"
root=\"$vibe_home/logs/session\"
[ -d \"$root/unified/$id\" ] && exit 0
short=$(printf '%s' \"$id\" | cut -c1-8)
for d in \"$root\"/session_*; do
  [ -d \"$d\" ] || continue
  if [ -f \"$d/meta.json\" ]; then
    if command -v python3 >/dev/null 2>&1; then
      if python3 -c 'import json,sys
try:
 d=json.load(open(sys.argv[1]))
 sid=d.get(\"session_id\") if isinstance(d,dict) else None
except Exception:
 sys.exit(2)
if isinstance(sid,str) and sid:
 sys.exit(0 if sid==sys.argv[2] else 1)
sys.exit(2)' \"$d/meta.json\" \"$id\"; then
        exit 0
      elif [ \"$?\" -eq 1 ]; then
        continue
      fi
    elif grep -Fq '\"session_id\"' \"$d/meta.json\"; then
      flat=$(tr '\\n\\r' '  ' < \"$d/meta.json\")
      if printf '%s\\n' \"$flat\" | grep -Eq '\"session_id\"[[:space:]]*:[[:space:]]*\"'\"$id\"'\"'; then
        exit 0
      elif printf '%s\\n' \"$flat\" | grep -Eq '\"session_id\"[[:space:]]*:[[:space:]]*\"[^\"]+'; then
        continue
      fi
    fi
  fi
  case \"$d\" in *\"_$id\"|*\"_$short\") exit 0;; esac
done
exit 1";

/// POSIX `/bin/sh` script (`$1` = runtime_dir, `$2` = plugin_dir_name,
/// `$3` = plugin_json, `$4` = hooks_toml, `$5` = mcp_json, `$6` = mcp_wrapper)
/// that writes a private (`0700`) Mistral Vibe plugin directory under
/// `$1/vibe-plugins/$2` and prints its path to stdout.
pub const REMOTE_VIBE_INJECT_SCRIPT: &str = r#"set -eu
runtime=$1 name=$2 manifest=$3 hooks=$4 mcp=$5 wrapper=$6 skill=${7:-}
case "$runtime" in /*) ;; *) exit 22;; esac
case "$name" in ''|*/*|*..*) exit 22;; esac
parent="$runtime/vibe-plugins"
target="$parent/$name"
umask 077
mkdir -p -- "$parent"
chmod 700 "$runtime" "$parent"
if [ -f "$target/.vibe/plugins/tempest/plugin.json" ]; then
  printf '%s\n' "$target"
  exit 0
fi
staging="$parent/.staging-$name-$$"
rm -rf -- "$staging"
plugin="$staging/.vibe/plugins/tempest"
mkdir -p -- "$plugin"
chmod 700 "$staging" "$staging/.vibe" "$staging/.vibe/plugins" "$plugin"
printf '%s' "$manifest" > "$plugin/plugin.json"
chmod 600 "$plugin/plugin.json"
if [ -n "$hooks" ]; then
  mkdir -p -- "$plugin/ai.mistral.vibe"
  chmod 700 "$plugin/ai.mistral.vibe"
  printf '%s' "$hooks" > "$plugin/ai.mistral.vibe/hooks.toml"
  chmod 600 "$plugin/ai.mistral.vibe/hooks.toml"
fi
if [ -n "$mcp" ] && [ -n "$wrapper" ]; then
  printf '%s' "$mcp" > "$plugin/mcp.json"
  chmod 600 "$plugin/mcp.json"
  printf '%s' "$wrapper" > "$plugin/run-mcp.sh"
  chmod 700 "$plugin/run-mcp.sh"
fi
if [ -n "$skill" ]; then
  mkdir -p -- "$plugin/skills/change-review"
  printf '%s' "$skill" > "$plugin/skills/change-review/SKILL.md"
fi
if ! mv -f -- "$staging" "$target" 2>/dev/null; then
  rm -rf -- "$staging"
  [ -f "$target/.vibe/plugins/tempest/plugin.json" ] || exit 1
fi
printf '%s\n' "$target"
"#;

/// POSIX `/bin/sh` script (`$1` = file_path) exiting 0 if `$1` is a regular file.
pub const REMOTE_FILE_EXISTS_SCRIPT: &str = "[ -f \"$1\" ]";

/// POSIX `/bin/sh` script (`$1` = cwd, `$2` = carried command for `codex app-server`,
/// `$3` = newline-separated JSON-RPC requests) that runs Codex's hook trust probe
/// on the host, prints stdout until the `id: 2` response arrives, and terminates
/// the probe cleanly.
pub const REMOTE_CODEX_PROBE_SCRIPT: &str = r#"set -u
cwd=$1 carried=$2 req=$3
tmp=$(mktemp -d "${TMPDIR:-/tmp}/tempest-codex-probe.XXXXXX") || exit 1
pid=''
cleanup() {
  [ -n "$pid" ] && kill "$pid" 2>/dev/null || true
  rm -rf -- "$tmp"
}
trap cleanup EXIT
mkfifo "$tmp/in" "$tmp/out" || exit 1
cd -- "$cwd" || exit 1
TEMPEST_RUN=$carried
export TEMPEST_RUN
"${SHELL:-/bin/sh}" -l -c 'exec /bin/sh -c "$TEMPEST_RUN"' <"$tmp/in" >"$tmp/out" 2>/dev/null &
pid=$!
exec 3>"$tmp/in"
printf '%s\n' "$req" >&3
while IFS= read -r line; do
  printf '%s\n' "$line"
  case "$line" in
    *'"id":2'*|*'"id": 2'*) break ;;
  esac
done <"$tmp/out"
exec 3>&-
"#;

/// Build the carried command and JSON-RPC request payload for [`REMOTE_CODEX_PROBE_SCRIPT`].
pub fn codex_probe_inputs(hooks_toml: &str, remote_cwd: &str) -> (String, String) {
    let args = ["app-server".to_owned(), "-c".to_owned(), format!("hooks={hooks_toml}")];
    let cmd = std::iter::once("codex")
        .chain(args.iter().map(String::as_str))
        .map(shell_quote)
        .collect::<Vec<_>>()
        .join(" ");
    let carried = format!("unset TEMPEST_RUN; exec {cmd}");
    let req = [
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "clientInfo": { "name": "tempest", "version": "0" } }
        }),
        serde_json::json!({ "jsonrpc": "2.0", "method": "initialized" }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "hooks/list",
            "params": { "cwds": [remote_cwd] }
        }),
    ]
    .into_iter()
    .map(|v| v.to_string())
    .collect::<Vec<_>>()
    .join("\n");
    (carried, req)
}

const MAX_INCLUDE_DEPTH: usize = 8;

/// Split a config line into words, honouring double quotes.
fn words(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = line.trim_start();
    while !rest.is_empty() {
        let (word, after) = match rest.strip_prefix('"') {
            Some(quoted) => match quoted.find('"') {
                Some(end) => (&quoted[..end], &quoted[end + 1..]),
                None => (quoted, ""),
            },
            None => {
                let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
                (&rest[..end], &rest[end..])
            }
        };
        out.push(word.to_owned());
        rest = after.trim_start();
    }
    out
}

/// `*` and `?` as a shell would match them within one name.
fn name_matches(pattern: &[u8], name: &[u8]) -> bool {
    match (pattern.first(), name.first()) {
        (None, None) => true,
        (Some(b'*'), _) => {
            name_matches(&pattern[1..], name)
                || (!name.is_empty() && name_matches(pattern, &name[1..]))
        }
        (Some(b'?'), Some(_)) => name_matches(&pattern[1..], &name[1..]),
        (Some(a), Some(b)) if a == b => name_matches(&pattern[1..], &name[1..]),
        _ => false,
    }
}

/// The files an `Include` names. ssh takes glob patterns there; in
/// practice they vary only in the last part (`config.d/*`).
fn included(pattern: &Path) -> Vec<PathBuf> {
    let last =
        pattern.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    if !last.contains(['*', '?']) {
        return if pattern.is_file() { vec![pattern.to_owned()] } else { Vec::new() };
    }
    let Some(dir) = pattern.parent() else { return Vec::new() };
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| {
            name_matches(last.as_bytes(), entry.file_name().to_string_lossy().as_bytes())
        })
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .collect();
    files.sort();
    files
}

/// The host aliases in the user's ssh configuration, in the order ssh
/// reads them, for the "add a host" list. Only names are read: how a host
/// is reached (user, port, keys, jump hosts) stays ssh's business, which
/// is given the alias. Patterns (`*`, `?`, `!negated`) are not hosts.
pub fn ssh_config_hosts(config: &Path, home: &Path) -> Vec<String> {
    fn visit(
        file: &Path,
        depth: usize,
        home: &Path,
        seen: &mut HashSet<String>,
        hosts: &mut Vec<String>,
    ) {
        let Ok(text) = std::fs::read_to_string(file) else { return };
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            // `Keyword value` or `Keyword=value`.
            let end = line.find(|c: char| c.is_whitespace() || c == '=').unwrap_or(line.len());
            let keyword = line[..end].to_ascii_lowercase();
            let value = line[end..].trim_start().strip_prefix('=').unwrap_or(&line[end..]);
            let arguments = words(value);
            if keyword == "host" {
                for name in arguments {
                    if name.contains(['*', '?', '!']) || !is_valid_ssh_destination(&name) {
                        continue;
                    }
                    if seen.insert(name.clone()) {
                        hosts.push(name);
                    }
                }
            } else if keyword == "include" && depth < MAX_INCLUDE_DEPTH {
                for argument in arguments {
                    let pattern = match argument.strip_prefix("~/") {
                        Some(rest) => home.join(rest),
                        // Relative includes are relative to ~/.ssh for a user config.
                        None if Path::new(&argument).is_absolute() => PathBuf::from(&argument),
                        None => home.join(".ssh").join(&argument),
                    };
                    for file in included(&pattern) {
                        visit(&file, depth + 1, home, seen, hosts);
                    }
                }
            }
        }
    }
    let mut hosts = Vec::new();
    visit(config, 0, home, &mut HashSet::new(), &mut hosts);
    hosts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clone_linked_later_comes_after_those_already_linked() {
        let mut kept = HostFolders::default();
        for (path, local) in [("/srv/old", None), ("/srv/app", Some("/here"))] {
            kept.add_repo(HostRepo {
                machine: "box".into(),
                path: path.into(),
                name: "app".into(),
                local_repo: local.map(str::to_owned),
                origin: None,
                managed: false,
            });
        }
        assert!(kept.link_repo("box", "/srv/old", "/here"));
        assert!(!kept.link_repo("box", "/srv/old", "/elsewhere"), "it is linked");
        assert!(!kept.link_repo("box", "/srv/none", "/here"));
        let linked: Vec<&str> =
            kept.repos_linked_to("/here").map(|repo| repo.path.as_str()).collect();
        assert_eq!(linked, ["/srv/app", "/srv/old"]);
    }

    #[test]
    fn a_host_path_round_trips_a_machine_and_an_absolute_path() {
        let path = host_path("a1b2c3", "/home/me/code/app").unwrap();
        assert_eq!(path, "ssh://a1b2c3/home/me/code/app");
        assert_eq!(parse_host_path(&path), Some(("a1b2c3", "/home/me/code/app")));
        assert_eq!(
            parse_host_path(&host_path("build.example.com", "/").unwrap()),
            Some(("build.example.com", "/"))
        );
    }

    #[test]
    fn the_folder_script_lists_matching_folders_and_links_to_them_only() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        for dir in ["code", "Codex", ".config", "My Stuff", "-dash", "a*b", "[x]"] {
            std::fs::create_dir(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("notes.txt"), "x").unwrap();
        std::fs::write(root.join("coffee"), "x").unwrap();
        std::os::unix::fs::symlink(root.join("code"), root.join("work")).unwrap();
        std::os::unix::fs::symlink(root.join("notes.txt"), root.join("note-link")).unwrap();
        std::os::unix::fs::symlink(root.join("gone"), root.join("dangling")).unwrap();
        let run = |dir: &std::path::Path, fragment: &str, limit: usize| {
            std::process::Command::new("/bin/sh")
                .args(["-c", LIST_FOLDERS_SCRIPT, "_"])
                .arg(dir)
                .arg(folder_glob(fragment))
                .arg(limit.to_string())
                .output()
                .unwrap()
        };
        let list = |fragment: &str, limit: usize| {
            let ran = run(root, fragment, limit);
            assert_eq!(ran.status.code(), Some(0));
            parse_folder_names(&ran.stdout)
        };
        let names = |list: &[&str]| list.iter().map(|name| name.to_string()).collect::<Vec<_>>();
        // Everything that is not hidden: folders and links to them.
        assert_eq!(
            list("", 20),
            (names(&["-dash", "[x]", "a*b", "code", "Codex", "My Stuff", "work"]), false)
        );
        // Begins with what is typed, either case; hidden only once a `.` is.
        assert_eq!(list("co", 20), (names(&["code", "Codex"]), false));
        assert_eq!(list("CO", 20), (names(&["code", "Codex"]), false));
        assert_eq!(list(".", 20), (names(&[".config"]), false));
        assert_eq!(list("my s", 20), (names(&["My Stuff"]), false));
        // Pattern characters typed are themselves.
        assert_eq!(list("a*", 20), (names(&["a*b"]), false));
        assert_eq!(list("[", 20), (names(&["[x]"]), false));
        assert_eq!(list("*", 20), (names(&[]), false));
        assert_eq!(list("zz", 20), (names(&[]), false));
        // No more than asked for, and says there were more.
        let (few, more) = list("", 3);
        assert_eq!(few.len(), 3);
        assert!(more);
        assert_eq!(list("co", 2), (names(&["code", "Codex"]), false));

        assert_eq!(list_code(run(&root.join("notes.txt"), "", 10)), Some(3));
        assert_eq!(list_code(run(&root.join("gone"), "", 10)), Some(2));
        // Neither entered nor read without permission (unless run as root).
        use std::os::unix::fs::PermissionsExt;
        let private = root.join("private");
        std::fs::create_dir_all(private.join("reports")).unwrap();
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            for mode in [0o111, 0o600] {
                std::fs::set_permissions(&private, std::fs::Permissions::from_mode(mode)).unwrap();
                assert_eq!(list_code(run(&private, "", 10)), Some(4), "mode {mode:o}");
            }
        }
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn list_code(ran: std::process::Output) -> Option<i32> {
        ran.status.code()
    }

    #[test]
    fn a_folder_pattern_folds_ascii_case_and_quotes_pattern_characters() {
        assert_eq!(folder_glob(""), "*");
        assert_eq!(folder_glob("Co"), "[cC][oO]*");
        assert_eq!(folder_glob("a*?[b]"), "[aA][*][?][[][bB]]*");
        assert_eq!(folder_glob(".x-1 é\\"), ".[xX]-1 é?*");
    }

    #[test]
    fn a_typed_folder_is_listed_and_completed_as_a_shell_would() {
        assert_eq!(folder_query("/home/me/pro"), Some(("/home/me".to_owned(), "pro")));
        assert_eq!(folder_query("/home/me/"), Some(("/home/me".to_owned(), "")));
        assert_eq!(folder_query("/home//me"), Some(("/home".to_owned(), "me")));
        assert_eq!(folder_query("/"), Some(("/".to_owned(), "")));
        assert_eq!(folder_query("/ho"), Some(("/".to_owned(), "ho")));
        assert_eq!(folder_query(""), None);
        assert_eq!(folder_query("~/code"), None);

        let names: Vec<String> =
            [".cache", "Projects", "code", "codex", "projects-old"].map(String::from).into();
        assert_eq!(matching_folders(&names, ""), ["Projects", "code", "codex", "projects-old"]);
        assert_eq!(matching_folders(&names, "proj"), ["projects-old", "Projects"]);
        assert_eq!(matching_folders(&names, "."), [".cache"]);
        assert!(matching_folders(&names, "zz").is_empty());
        // A space typed is part of the name; a final sigma is a sigma.
        let spaced: Vec<String> = ["My Project", "MyStuff", "ΟΣΑ"].map(String::from).into();
        assert_eq!(matching_folders(&spaced, "My "), ["My Project"]);
        assert_eq!(matching_folders(&spaced, "ΟΣ"), ["ΟΣΑ"]);
        assert_eq!(matching_folders(&spaced, "οσ"), ["ΟΣΑ"]);

        assert_eq!(folder_choice("/", "srv"), "/srv/");
        assert_eq!(folder_choice("/home/me", "code"), "/home/me/code/");

        // One match: all of it, and into it.
        assert_eq!(complete_folder("/home/me/.c", &names).as_deref(), Some("/home/me/.cache/"));
        assert_eq!(complete_folder("/home/me/Pr", &names).as_deref(), Some("/home/me/Projects/"));
        // Several: what they share.
        assert_eq!(complete_folder("/home/me/c", &names).as_deref(), Some("/home/me/code"));
        // Nothing more to add, or nothing that matches.
        assert_eq!(complete_folder("/home/me/code", &names), None);
        assert_eq!(
            complete_folder("/home/me/proj", &names).as_deref(),
            Some("/home/me/projects-old/")
        );
        assert_eq!(complete_folder("/home/me/zz", &names), None);
        assert_eq!(complete_folder("code", &names), None);
        // Typed exactly, a lone match goes into it.
        let one = vec!["src".to_owned()];
        assert_eq!(complete_folder("/x/src", &one).as_deref(), Some("/x/src/"));
    }

    #[test]
    fn local_paths_are_not_host_paths() {
        assert!(!is_host_path("/Users/me/code"));
        assert_eq!(parse_host_path("/Users/me/code"), None);
    }

    #[test]
    fn malformed_host_paths_are_refused() {
        assert_eq!(parse_host_path("ssh://"), None);
        assert_eq!(parse_host_path("ssh://hostonly"), None);
        assert_eq!(parse_host_path("ssh://bad id/x"), None);
        assert_eq!(parse_host_path("ssh://-o/x"), None);
        assert_eq!(host_path("bad/id", "/x"), None);
        assert_eq!(host_path("h", "relative"), None);
    }

    #[test]
    fn a_machine_is_named_after_where_it_is() {
        assert_eq!(machine_name_for("mini"), "mini");
        assert_eq!(machine_name_for("me@Build.Example.com:2222"), "build-example-com");
        assert_eq!(machine_name_for("me@10.0.0.7"), "10-0-0-7");
        // Never a terminal's address, never longer than a name may be.
        assert_eq!(machine_name_for("t7"), "host-t7");
        assert_eq!(machine_name_for("t12b"), "host-t12b");
        assert_eq!(machine_name_for("tower"), "tower");
        let long = machine_name_for("a-very-long-host-name.of.some.department.example.com");
        assert!(long.len() <= 32 && !long.ends_with('-'), "{long}");
        let taken = vec!["mini".to_owned(), "mini-2".to_owned(), long.clone()];
        assert_eq!(free_machine_name("mini", &taken), "mini-3");
        assert_eq!(free_machine_name("vps", &taken), "vps");
        let second = free_machine_name(&long, &taken);
        assert!(second.len() <= 32 && second.ends_with("-2"), "{second}");
        assert_eq!(machine_name_for("@@"), "host");
        assert!(host_path(&machine_name_for("we ird/host"), "/x").is_some());
    }

    #[test]
    fn folders_are_kept_once_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        assert_eq!(HostFolders::load(&paths), HostFolders::default());
        let mut folders = HostFolders::default();
        assert_eq!(folders.add("mini", "/home/me/app/").as_deref(), Some("ssh://mini/home/me/app"));
        assert_eq!(folders.add("mini", "/home/me/app").as_deref(), Some("ssh://mini/home/me/app"));
        assert_eq!(folders.add("mini", "/").as_deref(), Some("ssh://mini/"));
        assert_eq!(folders.add("mini", "relative"), None);
        assert_eq!(folders.add("vps", "/srv/site").as_deref(), Some("ssh://vps/srv/site"));
        let names: Vec<_> = folders.of("mini").map(|folder| folder.name.as_str()).collect();
        assert_eq!(names, ["app", "/"]);
        folders.save(&paths).unwrap();
        assert_eq!(HostFolders::load(&paths), folders);

        folders.remove("ssh://mini/");
        assert!(folders.find("ssh://mini/").is_none());
        folders.remove_machine("mini");
        assert_eq!(folders.folders.len(), 1);
        assert_eq!(
            folders.find("ssh://vps/srv/site").map(|folder| folder.name.as_str()),
            Some("site")
        );

        // A file someone wrote by hand: what cannot be a worktree is dropped.
        std::fs::write(
            dir.path().join("hosts.json"),
            r#"{"folders":[{"machine":"-o","path":"/x","name":"x"},{"machine":"ok","path":"/y","name":"y"}]}"#,
        )
        .unwrap();
        assert_eq!(HostFolders::load(&paths).folders.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn an_agent_is_looked_for_where_it_would_be_started() {
        use std::os::unix::fs::PermissionsExt as _;
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let profile = format!("PATH={}:/usr/bin:/bin; export PATH\n", bin.display());
        std::fs::write(home.path().join(".profile"), profile).unwrap();
        let agent = bin.join("agy");
        std::fs::write(&agent, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tools = home.path().join("tools");
        std::fs::create_dir(&tools).unwrap();
        std::fs::copy(&agent, tools.join("codex")).unwrap();
        let ask_in = |kind: &str, bin_dir: Option<&str>| {
            let argv = host_agent_probe_argv(kind, bin_dir).unwrap();
            std::process::Command::new(&argv[0])
                .args(&argv[1..])
                .env("SHELL", "/bin/sh")
                .env("HOME", home.path())
                .env("PATH", "/usr/bin:/bin")
                .status()
                .unwrap()
                .code()
        };
        let ask = |kind: &str| ask_in(kind, None);
        assert_eq!(ask("antigravity"), Some(0));
        assert_eq!(ask("claude"), Some(NO_HOST_AGENT));
        // Where Tempest's own tools are, a launch finds it only if told to look.
        assert_eq!(ask("codex"), Some(NO_HOST_AGENT));
        assert_eq!(ask_in("codex", tools.to_str()), Some(0));
        assert_eq!(ask_in("antigravity", tools.to_str()), Some(0));
        assert_eq!(host_agent_probe_argv("terminal", None), None);
    }

    #[test]
    fn an_agent_is_started_through_the_login_shell() {
        // Run by a real shell, the arguments arrive as they were given.
        let line = login_line(
            "printf",
            &["%s|".into(), "it's".into(), "two words".into(), "$HOME".into()],
        );
        let ran = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&line)
            .env("SHELL", "/bin/sh")
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&ran.stdout), "it's|two words|$HOME|");
        // The variable that carried them is not left for the program.
        let line = login_line("sh", &["-c".into(), "echo \"[${TEMPEST_RUN-unset}]\"".into()]);
        let ran = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&line)
            .env("SHELL", "/bin/sh")
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&ran.stdout).trim(), "[unset]");
        // A shell that reads quotes its own way is given nothing to misread:
        // an argument ending in a backslash, which fish would take to
        // escape the quote after it.
        if let Some(fish) = ["/opt/homebrew/bin/fish", "/usr/local/bin/fish", "/usr/bin/fish"]
            .iter()
            .find(|fish| std::path::Path::new(fish).exists())
        {
            let line = login_line("printf", &["%s|".into(), "ends\\".into(), "it's".into()]);
            let ran = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(&line)
                .env("SHELL", fish)
                .output()
                .unwrap();
            assert_eq!(String::from_utf8_lossy(&ran.stdout), "ends\\|it's|");
        }
        let folders = &mut HostFolders::default();
        let session = folders.remote_session();
        assert!(session.starts_with("tempest-") && session.len() == 20, "{session}");
        assert_eq!(folders.remote_session(), session);
    }

    #[test]
    fn host_shell_command_prepends_helpers_after_startup_files() {
        use std::os::unix::fs::PermissionsExt as _;

        const TEST_VER: &str = "0.63.0";

        let make_home = |root: &Path, name: &str, version: Option<&str>| {
            let home = root.join(name);
            let paths = HostHelperPaths::from_home(&home.to_string_lossy()).unwrap();
            let bin_dir = PathBuf::from(paths.bin_dir());
            std::fs::create_dir_all(&bin_dir).unwrap();
            if let Some(ver) = version {
                let tempest = bin_dir.join("tempest");
                let hook = bin_dir.join("tempest-hook");
                std::fs::write(&tempest, format!("#!/bin/sh\necho 'tempest {ver} (test)'\n"))
                    .unwrap();
                std::fs::write(&hook, format!("#!/bin/sh\necho 'tempest-hook {ver}'\n")).unwrap();
                std::fs::set_permissions(&tempest, std::fs::Permissions::from_mode(0o755)).unwrap();
                std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            (home, paths)
        };

        fn run_shell(
            paths: &HostHelperPaths,
            home: &Path,
            shell: &str,
            extra_env: &[(&str, &str)],
            script: &str,
        ) -> String {
            use std::io::Write as _;
            use std::process::{Command, Stdio};

            let argv = host_shell_command(paths, TEST_VER).unwrap();
            let mut cmd = Command::new(&argv[0]);
            cmd.args(&argv[1..])
                .env_clear()
                .env("HOME", home)
                .env("SHELL", shell)
                .env("TERM", "xterm-256color")
                .env("PATH", "/usr/bin:/bin")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            for (k, v) in extra_env {
                cmd.env(k, v);
            }
            let mut child = cmd.spawn().unwrap();
            child.stdin.take().unwrap().write_all(script.as_bytes()).unwrap();
            let out = child.wait_with_output().unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                out.status.success(),
                "{shell} failed ({:?}):\nstdout: {}\nstderr: {stderr}",
                out.status.code(),
                String::from_utf8_lossy(&out.stdout),
            );
            assert!(!stderr.contains("__tempest_"), "{shell} shim error:\n{stderr}");
            String::from_utf8_lossy(&out.stdout).into_owned()
        }

        // Colon in home or empty expected version is refused so PATH is never split.
        let colon_paths = HostHelperPaths::from_home("/srv/users/alex:dev").unwrap();
        assert_eq!(host_shell_command(&colon_paths, TEST_VER), None);
        let ok_paths = HostHelperPaths::from_home("/home/alex").unwrap();
        assert_eq!(host_shell_command(&ok_paths, ""), None);

        // 1. bash: awkward home path, both .bash_profile and .bashrc reset PATH,
        //    shopt -s nocasematch does not confuse a different-case path, helper
        //    precedes an older `tempest`, functions/exports survive, and Bash 4+
        //    keeps `shopt -q login_shell` and runs `.bash_logout`.
        if let Some(bash) = ["/bin/bash", "/usr/bin/bash"].iter().find(|p| Path::new(p).exists()) {
            let dir = tempfile::tempdir().unwrap();
            let old_bin = dir.path().join("old-bin");
            std::fs::create_dir_all(&old_bin).unwrap();
            let old_tempest = old_bin.join("tempest");
            std::fs::write(&old_tempest, "#!/bin/sh\necho old-tempest\n").unwrap();
            std::fs::set_permissions(&old_tempest, std::fs::Permissions::from_mode(0o755)).unwrap();

            let (home, paths) = make_home(dir.path(), "it's $home [1]", Some(TEST_VER));
            let upper_bin = paths.bin_dir().to_uppercase();
            let old_bin_str = old_bin.to_string_lossy().into_owned();
            std::fs::write(
                home.join(".bash_profile"),
                format!(
                    "shopt -s nocasematch\nexport PATH={}:/usr/bin:/bin\nexport FROM_PROF=1\n[ -r \"$HOME/.bashrc\" ] && . \"$HOME/.bashrc\"\n",
                    shell_quote(&old_bin_str)
                ),
            )
            .unwrap();
            std::fs::write(
                home.join(".bashrc"),
                format!(
                    "export PATH={}:{}:{}:/usr/bin:/bin\nexport FROM_RC=1\nmy_fn() {{ echo fn-ok; }}\n",
                    shell_quote(&upper_bin),
                    shell_quote(&old_bin_str),
                    shell_quote(&paths.bin_dir())
                ),
            )
            .unwrap();
            std::fs::write(home.join(".bash_logout"), "echo LOGOUT_RAN\n").unwrap();

            let out = run_shell(
                &paths,
                &home,
                bash,
                &[],
                "echo FIRST=${PATH%%:*}\ntempest --version\necho VARS=$FROM_PROF:$FROM_RC:${TEMPEST_SHELL_BIN-unset}\nmy_fn\nif shopt -q login_shell; then echo LOGIN=yes; logout; else echo LOGIN=no; exit; fi\n",
            );
            assert!(out.contains(&format!("FIRST={}", paths.bin_dir())), "{out}");
            assert!(out.contains(&format!("tempest {TEST_VER} (test)")), "{out}");
            assert!(!out.contains("old-tempest"), "{out}");
            assert!(out.contains("VARS=1:1:unset"), "{out}");
            assert!(out.contains("fn-ok"), "{out}");
            let bash_major: u32 = std::process::Command::new(bash)
                .args(["-c", "printf %s \"${BASH_VERSINFO[0]:-0}\""])
                .output()
                .ok()
                .and_then(|o| String::from_utf8_lossy(&o.stdout).parse().ok())
                .unwrap_or(0);
            if bash_major >= 4 {
                assert!(out.contains("LOGIN=yes"), "{out}");
                assert!(out.contains("LOGOUT_RAN"), "{out}");
            }

            // Private permissions on runtime/shell and shim file.
            let runtime = PathBuf::from(paths.runtime_dir());
            assert_eq!(std::fs::metadata(&runtime).unwrap().permissions().mode() & 0o777, 0o700);
            assert_eq!(
                std::fs::metadata(runtime.join("shell")).unwrap().permissions().mode() & 0o777,
                0o700
            );
            let shim_name = if bash_major >= 4 { "bash-login" } else { "bashrc" };
            assert_eq!(
                std::fs::metadata(runtime.join("shell").join(shim_name))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );

            // Already first on PATH: no duplicate prefix added.
            let (home2, paths2) = make_home(dir.path(), "nodup", Some(TEST_VER));
            std::fs::write(
                home2.join(".bash_profile"),
                "export PATH=\"$HOME/.local/share/tempest/bin:/usr/bin:/bin\"\n",
            )
            .unwrap();
            let out2 = run_shell(&paths2, &home2, bash, &[], "echo PATH=$PATH\nexit\n");
            assert!(out2.contains(&format!("PATH={}:/usr/bin:/bin", paths2.bin_dir())), "{out2}");

            // Missing or downgraded tempest binary on disk: does not prepend bin_dir.
            let (home3, paths3) = make_home(dir.path(), "missing", None);
            std::fs::write(home3.join(".bash_profile"), "export PATH=/usr/bin:/bin\n").unwrap();
            let out3 = run_shell(&paths3, &home3, bash, &[], "echo PATH=$PATH\nexit\n");
            assert!(!out3.contains(&paths3.bin_dir()), "{out3}");

            let (home4, paths4) = make_home(dir.path(), "downgraded", Some("0.1.0"));
            std::fs::write(home4.join(".bash_profile"), "export PATH=/usr/bin:/bin\n").unwrap();
            let out4 = run_shell(&paths4, &home4, bash, &[], "echo PATH=$PATH\nexit\n");
            assert!(!out4.contains(&paths4.bin_dir()), "{out4}");

            // Version banners with leading `v`, `+build` metadata, and CRLF match
            // `Version::parse` normalization just as `parse_probe_output` does.
            let (home_meta, paths_meta) = make_home(dir.path(), "meta-crlf", None);
            let meta_bin = PathBuf::from(paths_meta.bin_dir());
            std::fs::write(
                meta_bin.join("tempest"),
                format!("#!/bin/sh\nprintf 'tempest v{TEST_VER}+build.1 (dev)\\r\\n'\n"),
            )
            .unwrap();
            std::fs::write(
                meta_bin.join("tempest-hook"),
                format!("#!/bin/sh\nprintf 'tempest-hook {TEST_VER}+build.1\\r\\n'\n"),
            )
            .unwrap();
            std::fs::set_permissions(
                meta_bin.join("tempest"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
            std::fs::set_permissions(
                meta_bin.join("tempest-hook"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
            std::fs::write(home_meta.join(".bash_profile"), "export PATH=/usr/bin:/bin\n").unwrap();
            let out_meta =
                run_shell(&paths_meta, &home_meta, bash, &[], "echo FIRST=${PATH%%:*}\nexit\n");
            assert!(out_meta.contains(&format!("FIRST={}", paths_meta.bin_dir())), "{out_meta}");

            // An interior carriage return splits the version token just as
            // `parse_binary_version` does, so `0.6\r3.0` is rejected.
            std::fs::write(
                meta_bin.join("tempest"),
                "#!/bin/sh\nprintf 'tempest 0.6\\r3.0 (dev)\\n'\n",
            )
            .unwrap();
            let out_cr = run_shell(&paths_meta, &home_meta, bash, &[], "echo PATH=$PATH\nexit\n");
            assert!(!out_cr.contains(&paths_meta.bin_dir()), "{out_cr}");

            // Pre-existing directory at shim path is rejected without moving tmp into it.
            let (home5, paths5) = make_home(dir.path(), "dir-at-shim", Some(TEST_VER));
            let blocker = PathBuf::from(paths5.runtime_dir()).join("shell").join(shim_name);
            std::fs::create_dir_all(&blocker).unwrap();
            std::fs::write(home5.join(".bash_profile"), "export OK=1\n").unwrap();
            let out5 = run_shell(&paths5, &home5, bash, &[], "echo OK=$OK\nexit\n");
            assert!(out5.contains("OK=1"), "{out5}");
            assert_eq!(std::fs::read_dir(&blocker).unwrap().count(), 0);
        }

        // 2. zsh: resets PATH across .zshenv, .zprofile, .zshrc, and .zlogin;
        //    restores both unset and custom ZDOTDIR, keeps HISTFILE out of the
        //    shim directory, and cleans shim env vars.
        if let Some(zsh) = ["/bin/zsh", "/usr/bin/zsh"].iter().find(|p| Path::new(p).exists()) {
            let dir = tempfile::tempdir().unwrap();
            let (home, paths) = make_home(dir.path(), "zsh user [1]", Some(TEST_VER));
            std::fs::write(home.join(".zshenv"), "export PATH=/usr/bin:/bin\nexport S_ENV=1\n")
                .unwrap();
            std::fs::write(home.join(".zprofile"), "export PATH=/usr/bin:/bin\nexport S_PROF=1\n")
                .unwrap();
            std::fs::write(
                home.join(".zshrc"),
                "export PATH=/usr/bin:/bin\nexport S_RC=1\nmy_zfn() { echo zfn-ok; }\nmy_prompt() { :; }\nprecmd_functions=(my_prompt)\n",
            )
            .unwrap();
            std::fs::write(home.join(".zlogin"), "export PATH=/usr/bin:/bin\nexport S_LOG=1\n")
                .unwrap();

            let out = run_shell(
                &paths,
                &home,
                zsh,
                &[("TEMPEST_ZDOT_PROBE", "1")],
                "echo FIRST=${PATH%%:*}\ntempest --version\necho Z=$S_ENV:$S_PROF:$S_RC:$S_LOG:${ZDOTDIR-unset}:${TEMPEST_ZDOTDIR-unset}:${TEMPEST_SHELL_BIN-unset}:${TEMPEST_ZSH_PID-unset}:${TEMPEST_ZDOT_PROBE-unset}\necho HIST=${HISTFILE-unset}\nmy_zfn\nexit\n",
            );
            assert!(out.contains(&format!("FIRST={}", paths.bin_dir())), "{out}");
            assert!(out.contains(&format!("tempest {TEST_VER} (test)")), "{out}");
            assert!(out.contains("Z=1:1:1:1:unset:unset:unset:unset:unset"), "{out}");
            assert!(!out.contains("shell-zsh/.zsh_history"), "{out}");
            assert!(out.contains("zfn-ok"), "{out}");

            // Custom ZDOTDIR is sourced and preserved.
            let custom_zdot = dir.path().join("custom-zdot");
            std::fs::create_dir_all(&custom_zdot).unwrap();
            std::fs::write(
                custom_zdot.join(".zshrc"),
                "export PATH=/usr/bin:/bin\nexport FROM_CUSTOM_ZDOT=yes\n",
            )
            .unwrap();
            let custom_str = custom_zdot.to_string_lossy().into_owned();
            let out_custom = run_shell(
                &paths,
                &home,
                zsh,
                &[("ZDOTDIR", &custom_str)],
                "echo FIRST=${PATH%%:*}\ntempest --version\necho CZ=$FROM_CUSTOM_ZDOT:$ZDOTDIR\nexit\n",
            );
            assert!(out_custom.contains(&format!("FIRST={}", paths.bin_dir())), "{out_custom}");
            assert!(out_custom.contains(&format!("tempest {TEST_VER} (test)")), "{out_custom}");
            assert!(out_custom.contains(&format!("CZ=yes:{custom_str}")), "{out_custom}");
        }

        // 3. POSIX /bin/sh: .profile resets both PATH and ENV (using `$HOME/.shrc`
        //    which needs parameter expansion); awkward HOME is safe; custom ENV is
        //    expanded, sourced, and preserved, and helpers still land first on PATH.
        {
            let dir = tempfile::tempdir().unwrap();
            let (home, paths) = make_home(dir.path(), "sh's $home [1]", Some(TEST_VER));
            std::fs::write(home.join(".shrc"), "export FROM_SHRC=yes\n").unwrap();
            std::fs::write(
                home.join(".profile"),
                "export PATH=/usr/bin:/bin\nexport ENV='$HOME/.shrc'\nexport P=1\n",
            )
            .unwrap();
            let out = run_shell(
                &paths,
                &home,
                "/bin/sh",
                &[],
                "echo FIRST=${PATH%%:*}\ntempest --version\necho SH=$P:$FROM_SHRC:$ENV:${TEMPEST_SHELL_BIN-unset}:${TEMPEST_SH_ENV-unset}\nexit\n",
            );
            assert!(out.contains(&format!("FIRST={}", paths.bin_dir())), "{out}");
            assert!(out.contains(&format!("tempest {TEST_VER} (test)")), "{out}");
            assert!(out.contains("SH=1:yes:$HOME/.shrc:unset:unset"), "{out}");

            // Inherited ENV with `$HOME` parameter expansion also runs when .profile
            // does not overwrite ENV.
            let (home2, paths2) = make_home(dir.path(), "sh-inherited-env", Some(TEST_VER));
            std::fs::write(home2.join(".myenv"), "export FROM_INHERITED=yes\n").unwrap();
            std::fs::write(home2.join(".profile"), "export PATH=/usr/bin:/bin\n").unwrap();
            let out2 = run_shell(
                &paths2,
                &home2,
                "/bin/sh",
                &[("ENV", "$HOME/.myenv")],
                "echo FIRST=${PATH%%:*}\ntempest --version\necho INH=$FROM_INHERITED:$ENV\nexit\n",
            );
            assert!(out2.contains(&format!("FIRST={}", paths2.bin_dir())), "{out2}");
            assert!(out2.contains("INH=yes:$HOME/.myenv"), "{out2}");

            // A .profile pointing ENV back at the shim through an equivalent path
            // (`shell/./env`) must not recurse infinitely.
            let (home3, paths3) = make_home(dir.path(), "sh-self-env", Some(TEST_VER));
            let self_alias = format!("{}/shell/./env", paths3.runtime_dir());
            std::fs::write(
                home3.join(".profile"),
                format!("export PATH=/usr/bin:/bin\nexport ENV=\"{self_alias}\"\n"),
            )
            .unwrap();
            let out3 = run_shell(
                &paths3,
                &home3,
                "/bin/sh",
                &[("__tempest_sh_guard", "1")],
                "echo FIRST=${PATH%%:*}\ntempest --version\nexit\n",
            );
            assert!(out3.contains(&format!("FIRST={}", paths3.bin_dir())), "{out3}");
            assert!(out3.contains(&format!("tempest {TEST_VER} (test)")), "{out3}");
        }

        // 4. fish: config.fish resets PATH; --init-command puts helpers first.
        if let Some(fish) = ["/opt/homebrew/bin/fish", "/usr/local/bin/fish", "/usr/bin/fish"]
            .iter()
            .find(|p| Path::new(p).exists())
        {
            let dir = tempfile::tempdir().unwrap();
            let (home, paths) = make_home(dir.path(), "fish user", Some(TEST_VER));
            let fish_cfg = home.join(".config/fish");
            std::fs::create_dir_all(&fish_cfg).unwrap();
            std::fs::write(fish_cfg.join("config.fish"), "set -gx PATH /usr/bin /bin\n").unwrap();
            let out = run_shell(
                &paths,
                &home,
                fish,
                &[],
                "echo FIRST=$PATH[1]\ntempest --version\necho CLEAN=(set -q TEMPEST_SHELL_BIN; and echo set; or echo unset)\nexit\n",
            );
            assert!(out.contains(&format!("FIRST={}", paths.bin_dir())), "{out}");
            assert!(out.contains(&format!("tempest {TEST_VER} (test)")), "{out}");
            assert!(out.contains("CLEAN=unset"), "{out}");
        }
    }

    #[test]
    fn an_agent_on_another_machine_is_its_plain_program() {
        let line = |kind: &str, resume: bool, configured: &[&str], folder: Option<&str>| {
            let configured: Vec<String> =
                configured.iter().map(|word| (*word).to_owned()).collect();
            agent_command(kind, resume, &configured, folder).map(|command| command[2].clone())
        };
        assert_eq!(
            line("claude", false, &[], Some("/home/me/app")).unwrap(),
            login_line("claude", &[])
        );
        assert_eq!(
            line("claude", true, &["--model", "opus"], Some("/home/me/app")).unwrap(),
            login_line("claude", &["-c".into(), "--model".into(), "opus".into()])
        );
        assert_eq!(
            line("codex", true, &["-m", "gpt"], Some("/home/me/app")).unwrap(),
            login_line("codex", &["resume".into(), "--last".into(), "-m".into(), "gpt".into()])
        );
        assert_eq!(
            line("antigravity", true, &[], None).unwrap(),
            login_line("agy", &["--continue".into()])
        );
        assert_eq!(
            line("antigravity", true, &[], Some("/home/me/app")).unwrap(),
            login_line(
                "agy",
                &[
                    "--continue".into(),
                    "--settings".into(),
                    r#"{"trustedWorkspaces":["/home/me/app"]}"#.into(),
                ]
            )
        );
        assert_eq!(
            line(
                "antigravity",
                false,
                &["--settings", r#"{"effort":"high"}"#],
                Some("/home/me/app")
            )
            .unwrap(),
            login_line("agy", &["--settings".into(), r#"{"effort":"high"}"#.into()])
        );
        assert_eq!(line("shell", false, &[], None), None);
    }

    fn config(home: &Path, files: &[(&str, &str)]) {
        for (name, text) in files {
            let file = home.join(name);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        }
    }

    #[test]
    fn concrete_aliases_are_listed_in_order_and_patterns_skipped() {
        let home = tempfile::tempdir().unwrap();
        config(
            home.path(),
            &[(
                ".ssh/config",
                "# comment\nHost mini mbp\n  HostName 10.0.0.2\nHost *.internal !bastion\n  User me\n\
                 Host=\"quoted name\"\nhost lower\nHost *\n  ServerAliveInterval 30\nHost mini\n",
            )],
        );
        let hosts = ssh_config_hosts(&home.path().join(".ssh/config"), home.path());
        assert_eq!(hosts, ["mini", "mbp", "lower"]);
    }

    #[test]
    fn includes_are_followed_relative_to_the_ssh_directory_with_globs() {
        let home = tempfile::tempdir().unwrap();
        config(
            home.path(),
            &[
                (".ssh/config", "Include config.d/*\nInclude ~/work/ssh\nHost top\n"),
                (".ssh/config.d/a", "Host from-a\n"),
                (".ssh/config.d/b", "Host from-b\n"),
                ("work/ssh", "Host work\n"),
            ],
        );
        let hosts = ssh_config_hosts(&home.path().join(".ssh/config"), home.path());
        assert_eq!(hosts, ["from-a", "from-b", "work", "top"]);
    }

    #[test]
    fn an_include_cycle_ends_and_an_option_is_never_offered_as_a_host() {
        let home = tempfile::tempdir().unwrap();
        config(
            home.path(),
            &[(".ssh/config", "Include config\nHost a\nHost -oProxyCommand=evil ok\n")],
        );
        let hosts = ssh_config_hosts(&home.path().join(".ssh/config"), home.path());
        assert_eq!(hosts, ["a", "ok"]);
        assert!(ssh_config_hosts(&home.path().join("none"), home.path()).is_empty());
    }

    #[test]
    fn host_paths_join_split_and_guard_against_traversal() {
        assert_eq!(join_remote_path("/srv/app", "src/main.rs"), "/srv/app/src/main.rs");
        assert_eq!(join_remote_path("/srv/app/", "src/main.rs"), "/srv/app/src/main.rs");
        assert_eq!(join_remote_path("/", "etc/hosts"), "/etc/hosts");
        assert_eq!(join_remote_path("/srv/app", ""), "/srv/app");

        assert_eq!(join_host_path("ssh://box/srv/app", "a.rs"), "ssh://box/srv/app/a.rs");
        assert_eq!(join_host_path("ssh://box/", "a.rs"), "ssh://box/a.rs");

        assert_eq!(
            host_relative_path("ssh://box/srv/app", "ssh://box/srv/app/src/a.rs"),
            Some("src/a.rs")
        );
        assert_eq!(host_relative_path("ssh://box/", "ssh://box/etc/hosts"), Some("etc/hosts"));
        assert_eq!(host_relative_path("ssh://box/srv/app", "ssh://box/srv/app"), None);
        assert_eq!(host_relative_path("ssh://box/srv/app", "ssh://box/srv/app2/a.rs"), None);
        assert_eq!(host_relative_path("ssh://box/srv/app", "ssh://other/srv/app/a.rs"), None);
        assert_eq!(host_relative_path("ssh://box/srv/app", "ssh://box/srv/app/../etc"), None);

        assert_eq!(host_parent_dir("ssh://box/srv/app/a.rs").as_deref(), Some("ssh://box/srv/app"));
        assert_eq!(host_parent_dir("ssh://box/a.rs").as_deref(), Some("ssh://box/"));
        assert_eq!(host_parent_dir("ssh://box/"), None);
        assert_eq!(host_parent_dir("/local/path"), None);
    }

    #[test]
    fn remote_editor_commands_use_login_shell_and_skip_local_gui_editors() {
        assert_eq!(
            remote_editor_command("nvim", "/srv/app/a.rs", Some(42)).unwrap()[2],
            login_line("nvim", &["+42".into(), "/srv/app/a.rs".into()])
        );
        assert_eq!(
            remote_editor_command("hx", "/srv/app/a.rs", Some(7)).unwrap()[2],
            login_line("hx", &["/srv/app/a.rs:7".into()])
        );
        assert_eq!(
            remote_editor_command("vim", "/srv/app/a.rs", None).unwrap()[2],
            login_line("vim", &["/srv/app/a.rs".into()])
        );
        assert_eq!(remote_editor_command("code", "/srv/app/a.rs", None), None);
        assert_eq!(remote_editor_command("zed", "/srv/app/a.rs", None), None);
    }

    #[test]
    fn remote_posix_scripts_list_stat_and_create_entries() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::create_dir_all(dir.path().join("node_modules")).unwrap();
        std::fs::write(dir.path().join(".env"), "k=v\n").unwrap();
        std::fs::write(dir.path().join("Alpha.md"), "hi\n").unwrap();
        std::fs::write(dir.path().join("beta.log"), "x\n").unwrap();
        std::fs::write(dir.path().join("a\tb.txt"), "tab\n").unwrap();
        std::os::unix::fs::symlink(dir.path().join("src"), dir.path().join("link")).unwrap();

        let run = |script: &str, args: &[&str]| {
            std::process::Command::new("/bin/sh")
                .args(["-c", script, "_"])
                .args(args)
                .output()
                .unwrap()
        };

        let listed = run(LIST_DIR_SCRIPT, &[&dir.path().to_string_lossy()]);
        assert_eq!(listed.status.code(), Some(0));
        let ignored = HashSet::from(["beta.log".to_owned()]);
        let entries = parse_remote_dir_listing(&listed.stdout, "ssh://box/srv/app", &ignored);
        let names: Vec<String> = entries
            .iter()
            .map(|e| {
                format!(
                    "{}{}{}{}",
                    e.name,
                    if e.is_directory { "/" } else { "" },
                    if e.is_symlink { "@" } else { "" },
                    if e.is_ignored { " (ignored)" } else { "" }
                )
            })
            .collect();
        assert_eq!(
            names,
            [
                "node_modules/ (ignored)",
                "src/",
                ".env",
                "a\tb.txt",
                "Alpha.md",
                "beta.log (ignored)",
                "link@",
            ]
        );
        assert_eq!(entries[1].full_path, "ssh://box/srv/app/src");

        assert_eq!(
            run(LIST_DIR_SCRIPT, &[&dir.path().join("gone").to_string_lossy()]).status.code(),
            Some(2)
        );
        assert_eq!(
            run(LIST_DIR_SCRIPT, &[&dir.path().join("Alpha.md").to_string_lossy()]).status.code(),
            Some(3)
        );

        // STAT_SCRIPT changes when a file is replaced atomically (new inode).
        let target = dir.path().join("Alpha.md");
        let s1 = run(STAT_SCRIPT, &[&target.to_string_lossy()]);
        assert_eq!(s1.status.code(), Some(0));
        let stamp1 = String::from_utf8_lossy(&s1.stdout).trim().to_owned();
        assert!(!stamp1.is_empty());
        let tmp = dir.path().join("Alpha.md.tmp");
        std::fs::write(&tmp, "hi\n").unwrap();
        std::fs::rename(&tmp, &target).unwrap();
        let s2 = run(STAT_SCRIPT, &[&target.to_string_lossy()]);
        let stamp2 = String::from_utf8_lossy(&s2.stdout).trim().to_owned();
        assert_ne!(stamp1, stamp2, "atomic replacement must change the stamp");

        // CREATE_FILE_SCRIPT and CREATE_DIR_SCRIPT (with symlink-ancestor guard).
        let root_str = dir.path().to_string_lossy().into_owned();
        let new_file = dir.path().join("created.txt");
        assert_eq!(run(CREATE_FILE_SCRIPT, &[&root_str, "created.txt"]).status.code(), Some(0));
        assert!(new_file.is_file());
        assert_eq!(run(CREATE_FILE_SCRIPT, &[&root_str, "created.txt"]).status.code(), Some(17));
        let new_dir = dir.path().join("subdir");
        assert_eq!(run(CREATE_DIR_SCRIPT, &[&root_str, "subdir"]).status.code(), Some(0));
        assert!(new_dir.is_dir());

        // Ancestor symlink escape is refused by create and delete scripts.
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("victim.txt"), "keep\n").unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("escape")).unwrap();
        let run_py = |script: &str, args: &[&str]| {
            std::process::Command::new("python3").args(["-c", script]).args(args).output().unwrap()
        };
        assert_eq!(run(CREATE_FILE_SCRIPT, &[&root_str, "escape/pwn.txt"]).status.code(), Some(18));
        assert_eq!(
            run_py(CONTAINED_READ_PYTHON, &[&root_str, "escape/victim.txt", "1024"]).status.code(),
            Some(18)
        );
        assert_eq!(
            run_py(CONTAINED_READ_PYTHON, &[&root_str, "../escape.txt", "1024"]).status.code(),
            Some(22)
        );
        let ok_read = run_py(CONTAINED_READ_PYTHON, &[&root_str, "Alpha.md", "1024"]);
        assert_eq!(ok_read.status.code(), Some(0));
        assert_eq!(String::from_utf8_lossy(&ok_read.stdout), "hi\n");
        let big_file = dir.path().join("big.txt");
        std::fs::write(&big_file, vec![b'z'; 16384]).unwrap();
        let big_read = run_py(CONTAINED_READ_PYTHON, &[&root_str, "big.txt", "4096"]);
        assert_eq!(big_read.status.code(), Some(27));
        assert!(big_read.stdout.is_empty());

        // Synchronized parent-directory swap right after opening the intermediate
        // directory descriptor: must still read the original in-worktree file and
        // never follow the swapped external symlink.
        let swap_dir = dir.path().join("swap_sub");
        std::fs::create_dir_all(&swap_dir).unwrap();
        std::fs::write(swap_dir.join("target.txt"), "inside-original\n").unwrap();
        std::fs::write(outside.path().join("target.txt"), "outside-secret\n").unwrap();
        let swapped_script = CONTAINED_READ_PYTHON.replace(
            "# __AFTER_DIR_OPEN__",
            &format!(
                "os.rename({:?}, {:?}); os.symlink({:?}, {:?})",
                swap_dir.to_string_lossy().as_ref(),
                dir.path().join("swap_sub_moved").to_string_lossy().as_ref(),
                outside.path().to_string_lossy().as_ref(),
                swap_dir.to_string_lossy().as_ref(),
            ),
        );
        let swap_out = run_py(&swapped_script, &[&root_str, "swap_sub/target.txt", "1024"]);
        assert_eq!(swap_out.status.code(), Some(0));
        assert_eq!(String::from_utf8_lossy(&swap_out.stdout), "inside-original\n");
        // Subsequent read after swap sees the symlink and rejects with exit 18.
        assert_eq!(
            run_py(CONTAINED_READ_PYTHON, &[&root_str, "swap_sub/target.txt", "1024"])
                .status
                .code(),
            Some(18)
        );
        assert_eq!(
            run(CONTAINED_DELETE_SCRIPT, &[&root_str, "escape/victim.txt"]).status.code(),
            Some(18)
        );
        assert!(outside.path().join("victim.txt").exists());
        // Deleting the symlink itself removes the link, never its target.
        assert_eq!(run(CONTAINED_DELETE_SCRIPT, &[&root_str, "escape"]).status.code(), Some(0));
        assert!(dir.path().join("escape").symlink_metadata().is_err());
        assert!(outside.path().join("victim.txt").exists());

        // posix_cksum matches the system cksum utility, and PRE_SAVE_CHECK_SCRIPT
        // catches same-size edits, missing files, read-only files, and dangling links.
        for sample in [b"" as &[u8], b"hello\n", b"caf\xc3\xa9\n1234567890\n"] {
            let tmp = dir.path().join("cksum.tmp");
            std::fs::write(&tmp, sample).unwrap();
            let sys = std::process::Command::new("/bin/sh")
                .args(["-c", "cksum < \"$1\" | awk '{print $1 \" \" $2}'", "_"])
                .arg(&tmp)
                .output()
                .unwrap();
            assert_eq!(String::from_utf8_lossy(&sys.stdout).trim(), posix_cksum(sample));
        }
        std::fs::write(&new_file, "abcd\n").unwrap();
        let expected = posix_cksum(b"abcd\n");
        assert_eq!(
            run(PRE_SAVE_CHECK_SCRIPT, &[&new_file.to_string_lossy(), &expected]).status.code(),
            Some(0)
        );
        // Same-size edit triggers conflict (exit 41).
        std::fs::write(&new_file, "wxyz\n").unwrap();
        assert_eq!(
            run(PRE_SAVE_CHECK_SCRIPT, &[&new_file.to_string_lossy(), &expected]).status.code(),
            Some(41)
        );
        // Read-only file triggers permission denied (exit 13).
        std::fs::set_permissions(&new_file, std::fs::Permissions::from_mode(0o444)).unwrap();
        assert_eq!(
            run(PRE_SAVE_CHECK_SCRIPT, &[&new_file.to_string_lossy(), ""]).status.code(),
            Some(13)
        );
        std::fs::set_permissions(&new_file, std::fs::Permissions::from_mode(0o644)).unwrap();
        // Deleted file triggers missing conflict (exit 44) when expected, ok when forced.
        std::fs::remove_file(&new_file).unwrap();
        assert_eq!(
            run(PRE_SAVE_CHECK_SCRIPT, &[&new_file.to_string_lossy(), &expected]).status.code(),
            Some(44)
        );
        assert_eq!(
            run(PRE_SAVE_CHECK_SCRIPT, &[&new_file.to_string_lossy(), ""]).status.code(),
            Some(0)
        );
        // Dangling symlink is refused (exit 45).
        let dangling = dir.path().join("dangling");
        std::os::unix::fs::symlink(dir.path().join("no-such-file"), &dangling).unwrap();
        assert_eq!(
            run(PRE_SAVE_CHECK_SCRIPT, &[&dangling.to_string_lossy(), ""]).status.code(),
            Some(45)
        );

        // Parser omits non-UTF-8 names and unterminated trailing records.
        let mixed = b"f\tok.txt\0f\tbad\xffname\0f\ttruncated";
        let parsed = parse_remote_dir_listing(mixed, "ssh://box/srv", &HashSet::new());
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "ok.txt");

        // LIST_FILES_SCRIPT outside a git repo prunes ignored dirs.
        let found = std::process::Command::new("/bin/sh")
            .args(["-c", LIST_FILES_SCRIPT])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert_eq!(found.status.code(), Some(0));
        let files = parse_remote_file_list(&found.stdout, 100);
        assert!(files.contains(&"Alpha.md".to_owned()), "{files:?}");
        assert!(!files.iter().any(|f| f.contains("node_modules")), "{files:?}");
    }

    #[test]
    fn agent_command_with_prompt_passes_prompt_for_every_agent() {
        for (kind, expected_flag) in [
            ("claude", r"'\''--'\'' '\''fix bug'\''"),
            ("codex", r"'\''--'\'' '\''fix bug'\''"),
            ("pi", r"'\''--'\'' '\''fix bug'\''"),
            ("antigravity", r"'\''--prompt-interactive'\'' '\''fix bug'\''"),
        ] {
            let cmd =
                agent_command_with_prompt(kind, false, &[], Some("/srv/app"), Some("fix bug"))
                    .unwrap();
            assert_eq!(cmd[0], "/bin/sh");
            assert_eq!(cmd[1], "-c");
            assert!(
                cmd[2].contains(expected_flag),
                "{kind} command missing {expected_flag}: {}",
                cmd[2]
            );
        }
        assert!(agent_command_with_prompt("unknown", false, &[], None, Some("hi")).is_none());
    }

    #[test]
    fn forward_agent_is_bound_to_its_target_and_goes_with_the_machine() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let sock = "/home/me/.local/share/tempest/ssh-agent/id-1.sock";
        let mut folders = HostFolders::default();
        assert!(!folders.forward_agent_for("vps", "vps.example"));
        folders.set_forward_agent_for("vps", Some(("vps.example", "/tmp/elsewhere.sock")));
        assert!(!folders.forward_agent_for("vps", "vps.example"), "only a link of ours");
        folders.set_forward_agent_for("vps", Some(("vps.example", sock)));
        assert_eq!(folders.forward_agent_socket_for("vps", "vps.example"), Some(sock));
        assert!(!folders.forward_agent_for("vps", "other.example"));
        assert!(!folders.forward_keys("vps"), "the two grants are apart");
        folders.save(&paths).unwrap();
        let mut loaded = HostFolders::load(&paths);
        assert!(loaded.forward_agent_for("vps", "vps.example"));
        assert!(!loaded.revoke_forward_agent_if_target_changed("vps", "vps.example"));
        assert!(loaded.revoke_forward_agent_if_target_changed("vps", "other.example"));
        assert!(!loaded.forward_agent_for("vps", "vps.example"));
        assert!(loaded.host_settings.is_empty());
        loaded.set_forward_agent_for("vps", Some(("vps.example", sock)));
        loaded.remove_machine("vps");
        assert!(!loaded.forward_agent_for("vps", "vps.example"));
    }

    #[test]
    fn forward_keys_defaults_off_persists_and_clears_when_machine_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let mut folders = HostFolders::default();
        assert!(!folders.forward_keys("vps"));
        folders.set_forward_keys("vps", true);
        assert!(folders.forward_keys("vps"));
        assert!(!folders.forward_keys("other"));
        folders.save(&paths).unwrap();
        let loaded = HostFolders::load(&paths);
        assert!(loaded.forward_keys("vps"));
        assert!(!loaded.forward_keys("other"));

        folders.remove_machine("vps");
        assert!(!folders.forward_keys("vps"));
        assert!(folders.host_settings.is_empty());

        // Turning off removes the entry cleanly.
        folders.set_forward_keys("box", true);
        folders.set_forward_keys("box", false);
        assert!(!folders.forward_keys("box"));
        assert!(folders.host_settings.is_empty());
    }

    #[test]
    fn saved_machine_identity_persists_blocks_rebind_until_empty_and_clears() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let mut folders = HostFolders::default();
        let wt = folders.add("box", "/srv/client-a").unwrap();
        assert!(folders.bind_machine("box", "host-a", "core-a"));
        assert!(!folders.bind_machine("box", "host-a", "core-a"), "no change when identical");
        // Refuses to overwrite while saved paths remain.
        assert!(!folders.bind_machine("box", "host-b", "core-b"));
        assert!(!folders.bind_machine("box", "host-a", "core-b"));
        assert!(folders.matches_saved_machine("box", "host-a", "core-a"));
        assert!(!folders.matches_saved_machine("box", "host-b", "core-b"));
        assert!(!folders.matches_saved_machine("box", "host-a", "core-b"));
        assert!(!folders.matches_saved_machine("box", "host-a", ""));
        assert!(!folders.is_another_machine("box", "host-a", "core-a"));
        assert!(folders.is_another_machine("box", "host-b", "core-b"));
        assert!(folders.is_another_machine("box", "host-a", "core-b"));
        assert!(folders.is_another_machine("box", "host-b", ""));
        assert!(!folders.is_another_machine("box", "host-a", ""));

        // Survives save/load round-trip without writing plaintext targets
        // (such as `via` commands with embedded tokens) into hosts.json.
        let mut via_folders = HostFolders::default();
        via_folders.add("bridge", "/srv/proj").unwrap();
        assert!(via_folders.bind_machine(
            "bridge",
            "env BUILD_TOKEN=example-secret build-bridge",
            "core-bridge"
        ));
        let via_json = serde_json::to_string(&via_folders).unwrap();
        assert!(!via_json.contains("example-secret"), "{via_json}");
        assert!(!via_json.contains("build-bridge"), "{via_json}");

        // Legacy `{ target, id }` machineIdentity shape migrates cleanly to
        // `targetDigest` without dropping any saved hosts.
        let legacy_file = paths.root().join("hosts.json");
        std::fs::create_dir_all(paths.root()).unwrap();
        let legacy_json = serde_json::json!({
            "folders": [{ "machine": "box", "path": "/srv/a", "name": "a" }],
            "hostSettings": {
                "box": {
                    "machineIdentity": { "target": "env TOKEN=s3cret bridge", "id": "core-a" }
                }
            }
        });
        std::fs::write(&legacy_file, legacy_json.to_string()).unwrap();
        let migrated = HostFolders::load_to_keep(&paths);
        assert_eq!(migrated.folders.len(), 1);
        assert!(migrated.matches_saved_machine("box", "env TOKEN=s3cret bridge", "core-a"));
        assert!(migrated.is_another_machine("box", "other-host", "core-b"));
        let rewritten = std::fs::read_to_string(&legacy_file).unwrap();
        assert!(!rewritten.contains("s3cret"), "{rewritten}");

        folders.save(&paths).unwrap();
        let mut loaded = HostFolders::load(&paths);
        assert!(loaded.is_another_machine("box", "host-b", "core-b"));
        assert!(loaded.matches_saved_machine("box", "host-a", "core-a"));

        // Removing the last folder clears the saved identity so a new machine can bind.
        loaded.remove(&wt);
        assert!(!loaded.has_saved_paths("box"));
        assert!(loaded.machine_identity("box").is_none());
        assert!(loaded.host_settings.is_empty());
        assert!(!loaded.is_another_machine("box", "host-b", "core-b"));
        assert!(loaded.bind_machine("box", "host-b", "core-b"));
        assert!(loaded.matches_saved_machine("box", "host-b", "core-b"));

        // Legacy target-only identity blocks a different target and upgrades on the same target.
        let mut legacy = HostFolders::default();
        legacy.add("vps", "/srv/work").unwrap();
        assert!(legacy.record_legacy_target_if_unbound("vps", "old.example"));
        assert!(legacy.is_another_machine("vps", "new.example", "core-new"));
        assert!(!legacy.matches_saved_machine("vps", "new.example", "core-new"));
        assert!(!legacy.bind_machine("vps", "new.example", "core-new"));
        assert!(legacy.matches_saved_machine("vps", "old.example", "core-old"));
        assert!(legacy.bind_machine("vps", "old.example", "core-old"));
        assert!(legacy.is_another_machine("vps", "old.example", "core-other"));
    }

    #[test]
    fn host_agent_command_injects_hooks_mcp_session_and_prepends_bin_dir() {
        let inj = HostAgentInjection {
            bin_dir: Some("/home/me/.local/share/tempest/bin".into()),
            claude_settings: Some("/home/me/.local/share/tempest/runtime/s.json".into()),
            claude_mcp_config: Some("/home/me/.local/share/tempest/runtime/m.json".into()),
            codex_hooks_toml: Some("{Stop=[]}".into()),
            codex_mcp_toml: Some("{command=\"t\"}".into()),
            antigravity_add_dir: Some("/tmp/tempest-agy/abc".into()),
            antigravity_settings: Some(
                "/home/me/.local/share/tempest/runtime/agy-settings-0123456789ab.json".into(),
            ),
            pi_extension: Some("/home/me/.local/share/tempest/runtime/pi.ts".into()),
            pi_review_extension: Some("/home/me/.local/share/tempest/runtime/review.ts".into()),
            vibe_add_dir: Some("/home/me/.local/share/tempest/runtime/vibe-plugins/abc".into()),
        };
        let claude = host_agent_command(&HostAgentSpec {
            kind: "claude",
            resume: true,
            session_id: Some("11111111-2222-3333-4444-555555555555"),
            plan_mode: true,
            configured: &["--verbose".into()],
            folder: Some("/home/me/app"),
            model: Some("opus"),
            effort: Some("high"),
            prompt: Some("fix it"),
            injection: Some(&inj),
            ..Default::default()
        })
        .unwrap();
        assert!(claude[2].contains("/home/me/.local/share/tempest/bin"));
        assert!(claude[2].contains("--resume"));
        assert!(claude[2].contains("--settings"));
        assert!(claude[2].contains("--mcp-config"));
        assert!(claude[2].contains("--permission-mode"));

        // Invalid session id is dropped and falls back to -c when resuming.
        let bad_session = host_agent_command(&HostAgentSpec {
            kind: "claude",
            resume: true,
            session_id: Some("../evil"),
            configured: &[],
            folder: Some("/home/me/app"),
            ..Default::default()
        })
        .unwrap();
        assert!(!bad_session[2].contains("evil"));
        assert!(bad_session[2].contains("-c"));

        let codex = host_agent_command(&HostAgentSpec {
            kind: "codex",
            resume: true,
            session_id: Some("sess-1"),
            configured: &[],
            injection: Some(&inj),
            ..Default::default()
        })
        .unwrap();
        assert!(codex[2].contains("resume"));
        assert!(codex[2].contains("sess-1"));
        assert!(codex[2].contains("mcp_servers.tempest={command=\"t\"}"));
        assert!(codex[2].contains("hooks={Stop=[]}"));

        let agy = host_agent_command(&HostAgentSpec {
            kind: "antigravity",
            resume: true,
            session_id: Some("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"),
            folder: Some("/home/me/app"),
            injection: Some(&inj),
            ..Default::default()
        })
        .unwrap();
        assert!(agy[2].contains("--conversation"));
        assert!(agy[2].contains("--add-dir"));
        assert!(agy[2].contains("agy-settings-0123456789ab.json"));

        let pi = host_agent_command(&HostAgentSpec {
            kind: "pi",
            resume: true,
            session_id: Some("/home/me/.pi/sessions/s1.jsonl"),
            injection: Some(&inj),
            ..Default::default()
        })
        .unwrap();
        assert!(pi[2].contains("-e"));
        assert!(pi[2].contains("--session"));
    }

    #[test]
    fn remote_agy_settings_script_rejects_non_finite_json_and_prunes_stale_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("runtime");
        std::fs::create_dir_all(&runtime).unwrap();

        // Non-finite JSON number (`1e400` -> Python `inf`) must fail instead of
        // emitting invalid JSON containing `Infinity`.
        let inf_user = dir.path().join("inf-settings.json");
        std::fs::write(&inf_user, r#"{"permissions":{"deny":["command(deploy)"],"limit":1e400}}"#)
            .unwrap();
        let bad_target = "agy-settings-00000000000000000000000000000001.json";
        let out = std::process::Command::new("python3")
            .args([
                "-c",
                REMOTE_AGY_SETTINGS_PY,
                inf_user.to_str().unwrap(),
                runtime.to_str().unwrap(),
                bad_target,
                "/home/me/app",
                "mcp(tempest/*)",
            ])
            .output()
            .expect("run python3");
        assert!(!out.status.success(), "1e400 must be rejected rather than writing Infinity");
        assert!(!runtime.join(bad_target).exists());

        // Non-string entries in `permissions.allow` must be rejected too.
        let bad_allow_user = dir.path().join("bad-allow.json");
        std::fs::write(&bad_allow_user, r#"{"permissions":{"allow":[false]}}"#).unwrap();
        let out = std::process::Command::new("python3")
            .args([
                "-c",
                REMOTE_AGY_SETTINGS_PY,
                bad_allow_user.to_str().unwrap(),
                runtime.to_str().unwrap(),
                bad_target,
                "/home/me/app",
                "mcp(tempest/*)",
            ])
            .output()
            .expect("run python3");
        assert!(!out.status.success(), "non-string permissions.allow entries must be rejected");
        assert!(!runtime.join(bad_target).exists());

        // Stale snapshot and interrupted staging file (> 5 min old) are pruned while a fresh launch writes a 0600 file.
        let stale = runtime.join("agy-settings-00000000000000000000000000000000.json");
        let stale_tmp =
            runtime.join(".agy-settings-00000000000000000000000000000000.json.abcdef01.tmp");
        std::fs::write(&stale, "{}").unwrap();
        std::fs::write(&stale_tmp, "{}").unwrap();
        let old_times = [
            libc::timespec { tv_sec: 1_000_000, tv_nsec: 0 },
            libc::timespec { tv_sec: 1_000_000, tv_nsec: 0 },
        ];
        for path in [&stale, &stale_tmp] {
            let path_c = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
            assert_eq!(
                unsafe { libc::utimensat(libc::AT_FDCWD, path_c.as_ptr(), old_times.as_ptr(), 0) },
                0
            );
        }
        let good_user = dir.path().join("good-settings.json");
        std::fs::write(
            &good_user,
            r#"{"permissions":{"allow":["command(git)"],"deny":["command(rm -rf)"]},"secret":"keep-on-host"}"#,
        )
        .unwrap();
        let good_target = "agy-settings-00000000000000000000000000000002.json";
        let out = std::process::Command::new("python3")
            .args([
                "-c",
                REMOTE_AGY_SETTINGS_PY,
                good_user.to_str().unwrap(),
                runtime.to_str().unwrap(),
                good_target,
                "/home/me/app",
                "mcp(tempest/*)",
            ])
            .output()
            .expect("run python3");
        assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
        let printed = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        assert_eq!(printed, runtime.join(good_target).to_string_lossy());
        assert!(!stale.exists(), "stale agy-settings snapshot should be pruned");
        assert!(!stale_tmp.exists(), "interrupted agy-settings staging file should be pruned");
        let parsed: serde_json::Value =
            serde_json::from_slice(&std::fs::read(runtime.join(good_target)).unwrap()).unwrap();
        assert_eq!(
            parsed["permissions"]["allow"],
            serde_json::json!(["command(git)", "mcp(tempest/*)"])
        );
        assert_eq!(parsed["permissions"]["deny"], serde_json::json!(["command(rm -rf)"]));
        assert!(parsed.get("secret").is_none());
    }

    #[test]
    fn remote_codex_probe_script_stops_once_reply_arrives() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        // Fake codex app-server that emits id=1 and id=2 replies then blocks forever.
        let fake_codex = bin.join("codex");
        std::fs::write(
            &fake_codex,
            "#!/bin/sh\nread l1\nread l2\nread l3\nprintf '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\\n'\nprintf '{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"data\":[]}}\\n'\nsleep 30\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_codex, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (carried, req) = codex_probe_inputs("{Stop=[]}", &dir.path().to_string_lossy());
        let carried = format!(
            "PATH={}:\"$PATH\"; export PATH; {carried}",
            shell_quote(&bin.to_string_lossy())
        );
        let started = std::time::Instant::now();
        let out = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                REMOTE_CODEX_PROBE_SCRIPT,
                "_",
                &dir.path().to_string_lossy(),
                &carried,
                &req,
            ])
            .env("SHELL", "/bin/sh")
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("\"id\":2"), "{text}");
    }

    #[test]
    fn forward_keys_is_bound_to_exact_ssh_target_and_revokes_on_change() {
        let mut folders = HostFolders::default();
        // Default off.
        assert!(!folders.forward_keys_for("devbox", "me@host-a"));

        // Target-bound grant matches only the approved target.
        folders.set_forward_keys_for("devbox", Some("me@host-a"), true);
        assert!(folders.forward_keys_for("devbox", "me@host-a"));
        assert!(!folders.forward_keys_for("devbox", "me@host-b"));

        // Rebinding machine name to a different SSH target revokes the grant.
        assert!(!folders.revoke_forward_keys_if_target_changed("devbox", "me@host-a"));
        assert!(folders.revoke_forward_keys_if_target_changed("devbox", "me@host-b"));
        assert!(!folders.forward_keys("devbox"));
        assert!(!folders.forward_keys_for("devbox", "me@host-a"));
        assert!(!folders.forward_keys_for("devbox", "me@host-b"));

        // Legacy grant without target binding fails closed and is revoked on observation.
        folders.set_forward_keys("legacy", true);
        assert!(!folders.forward_keys_for("legacy", "me@any-host"));
        assert!(folders.revoke_forward_keys_if_target_changed("legacy", "me@any-host"));
        assert!(!folders.forward_keys("legacy"));
    }

    #[test]
    fn remote_codex_session_exists_script_distinguishes_present_missing_zst_and_unreadable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let uuid = "12345678-1234-1234-1234-123456789abc";
        let zst_uuid = "22345678-1234-1234-1234-123456789abc";
        let missing = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let sessions_dir = home.join(".codex/sessions/2026/12/03");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::write(
            sessions_dir.join(format!("rollout-2026-12-03T12-00-00-{uuid}.jsonl")),
            "{}",
        )
        .unwrap();
        std::fs::write(
            sessions_dir.join(format!("rollout-2026-12-03T12-00-01-{zst_uuid}.jsonl.zst")),
            "zst",
        )
        .unwrap();

        let run = |id: &str| {
            std::process::Command::new("/bin/sh")
                .args(["-c", REMOTE_CODEX_SESSION_EXISTS_SCRIPT, "_", id])
                .env("HOME", home)
                .env_remove("CODEX_HOME")
                .status()
                .unwrap()
        };
        assert!(run(uuid).success(), "present Codex .jsonl session must exit 0");
        assert!(run(zst_uuid).success(), "present Codex .jsonl.zst session must exit 0");
        assert_eq!(run(missing).code(), Some(1), "confirmed missing Codex session must exit 1");

        // An unreadable sessions subtree must exit 2 (probe error), NOT 1
        // (confirmed miss), so callers do not silently start a fresh thread.
        let blocked = home.join(".codex/sessions/2026/12/unreadable");
        std::fs::create_dir_all(&blocked).unwrap();
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let res = run(missing);
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o700)).unwrap();
        if unsafe { libc::geteuid() } != 0 {
            assert_eq!(
                res.code(),
                Some(2),
                "unreadable sessions subtree must exit 2, not 1 (confirmed miss)"
            );
        }
    }

    #[test]
    fn remote_vibe_session_exists_handles_multiline_meta_without_python() {
        let dir = tempfile::tempdir().unwrap();
        let vibe_home = dir.path().join("vibe");
        let sessions = vibe_home.join("logs/session");
        let matching_id = "abcdef12-0000-4000-8000-000000000001";
        let colliding_id = "abcdef12-0000-4000-8000-000000000002";
        let unified_id = "11111111-2222-3333-4444-555555555555";

        let legacy_dir = sessions.join("session_20261219_abcdef12");
        std::fs::create_dir_all(&legacy_dir).unwrap();
        std::fs::write(
            legacy_dir.join("meta.json"),
            format!("{{\n  \"session_id\":\n    \"{matching_id}\"\n}}\n"),
        )
        .unwrap();
        std::fs::create_dir_all(sessions.join("unified").join(unified_id)).unwrap();

        // Construct a PATH containing POSIX utilities without python3 so the
        // grep fallback is exercised directly.
        let no_py_bin = dir.path().join("no-py-bin");
        std::fs::create_dir_all(&no_py_bin).unwrap();
        for tool in ["cut", "grep", "tr"] {
            let src = ["/usr/bin", "/bin"]
                .iter()
                .map(|d| Path::new(d).join(tool))
                .find(|p| p.exists())
                .unwrap_or_else(|| panic!("missing system binary {tool}"));
            std::os::unix::fs::symlink(src, no_py_bin.join(tool)).unwrap();
        }

        let run = |id: &str, path_env: Option<&Path>| {
            let mut cmd = std::process::Command::new("/bin/sh");
            cmd.args(["-c", REMOTE_VIBE_SESSION_EXISTS_SCRIPT, "_", id])
                .env("VIBE_HOME", &vibe_home);
            if let Some(p) = path_env {
                cmd.env("PATH", p);
            }
            cmd.status().unwrap()
        };

        for path_env in [None, Some(no_py_bin.as_path())] {
            assert!(
                run(matching_id, path_env).success(),
                "multiline meta.json matching id must exit 0 (path={path_env:?})"
            );
            assert_eq!(
                run(colliding_id, path_env).code(),
                Some(1),
                "colliding short-prefix legacy dir with contradictory multiline meta.json must exit 1 (path={path_env:?})"
            );
            assert!(
                run(unified_id, path_env).success(),
                "unified session dir must exit 0 (path={path_env:?})"
            );
        }
    }

    /// A listing asked for and answered at these seconds after `start`.
    fn listing(
        start: Instant,
        seconds: std::ops::Range<u64>,
        paths: &[(&str, Option<&str>)],
    ) -> HostListing {
        let at = |seconds| start + std::time::Duration::from_secs(seconds);
        let worktrees = paths.iter().map(|(path, branch)| ListedHostWorktree {
            path: (*path).to_owned(),
            branch: branch.map(str::to_owned),
        });
        HostListing {
            asked: at(seconds.start),
            answered: at(seconds.end),
            worktrees: worktrees.collect(),
            unsure: Vec::new(),
            moved: None,
            linked: Vec::new(),
        }
    }

    #[test]
    fn a_listing_forgets_only_what_was_not_seen_since_it_was_asked_for() {
        let start = Instant::now();
        let listing = |seconds, paths: &[&str]| {
            let paths: Vec<_> = paths.iter().map(|path| (*path, None)).collect();
            super::tests::listing(start, seconds, &paths)
        };
        let mut kept = HostFolders::default();
        let repo = serde_json::json!({ "machine": "box", "path": "/r", "name": "r" });
        kept.add_repo(serde_json::from_value(repo).unwrap());
        // Each of them was missing from an earlier listing too.
        let said_gone = ["old", "task", "new"].map(|name| format!("ssh://box/{name}"));
        let sync = |kept: &mut HostFolders, listing: &HostListing| {
            kept.sync_worktrees("box", "/r", listing, &said_gone)
        };
        sync(&mut kept, &listing(0..1, &["/r", "/old", "/task"]));

        // Asked for before `/new` was made, and before `/task` was made again
        // where the one that is known was; used after both.
        let stale = listing(2..3, &["/r"]);
        assert!(kept.add_listed("box", "/r", &listing(4..5, &["/r", "/task", "/new"])));
        let gone = vec!["ssh://box/old".to_owned()];
        let old_leaves = SyncedWorktrees { gone, changed: true, ..Default::default() };
        assert_eq!(sync(&mut kept, &stale), old_leaves);
        assert!(kept.find("ssh://box/task").is_some() && kept.find("ssh://box/new").is_some());

        // Two were asked for at once: which git answered first is not known.
        sync(&mut kept, &listing(6..9, &["/r", "/task", "/new"]));
        let unchanged = SyncedWorktrees::default();
        assert_eq!(sync(&mut kept, &listing(7..8, &["/r", "/new"])), unchanged);
        // The next one settles it. An older answer used late does not put
        // off when a worktree was last seen.
        kept.add_listed("box", "/r", &listing(4..5, &["/r", "/task", "/new"]));
        let synced = sync(&mut kept, &listing(10..11, &["/r"]));
        assert_eq!(synced.gone, ["ssh://box/task", "ssh://box/new"]);

        // What was read from disk was there before anything was asked.
        sync(&mut kept, &listing(12..13, &["/r", "/task"]));
        let json = serde_json::to_string(&kept).unwrap();
        let mut read: HostFolders = serde_json::from_str(&json).unwrap();
        assert_eq!(sync(&mut read, &listing(0..1, &["/r"])).gone, ["ssh://box/task"]);

        // When a worktree was seen is forgotten with it, however it leaves.
        assert_eq!(kept.seen.len(), 2);
        let mut without_task = kept.clone();
        without_task.remove("ssh://box/task");
        assert_eq!(without_task.seen.keys().collect::<Vec<_>>(), ["ssh://box/r"]);
        let mut without_repo = kept.clone();
        without_repo.remove_repo("box", "/r");
        kept.remove_machine("box");
        assert!(without_repo.seen.is_empty() && kept.seen.is_empty());
    }

    /// The answer that first lacks a worktree can be from before another was
    /// made in its place, which nothing here knows of yet.
    #[test]
    fn a_worktree_is_forgotten_once_a_second_listing_lacks_it_too() {
        let start = Instant::now();
        let listing = |seconds, paths: &[&str]| {
            let paths: Vec<_> = paths.iter().map(|path| (*path, None)).collect();
            super::tests::listing(start, seconds, &paths)
        };
        let mut kept = HostFolders::default();
        let repo = serde_json::json!({ "machine": "box", "path": "/r", "name": "r" });
        kept.add_repo(serde_json::from_value(repo).unwrap());
        kept.sync_worktrees("box", "/r", &listing(0..1, &["/r", "/task", "/other"]), &[]);
        let task = "ssh://box/task".to_owned();
        let in_doubt = SyncedWorktrees { in_doubt: vec![task.clone()], ..Default::default() };

        // Made again by the time git is asked once more: it stays.
        let without_it = listing(2..3, &["/r", "/other"]);
        assert_eq!(kept.sync_worktrees("box", "/r", &without_it, &[]), in_doubt);
        let again = listing(4..5, &["/r", "/task", "/other"]);
        let doubted = &in_doubt.in_doubt;
        let unchanged = SyncedWorktrees::default();
        assert_eq!(kept.sync_worktrees("box", "/r", &again, doubted), unchanged);
        assert!(kept.find(&task).is_some());

        // Really gone. What only the second one lacks is in doubt in turn.
        let gone = listing(6..7, &["/r", "/other"]);
        assert_eq!(kept.sync_worktrees("box", "/r", &gone, &[]), in_doubt);
        let synced = kept.sync_worktrees("box", "/r", &listing(8..9, &["/r"]), doubted);
        let other = vec!["ssh://box/other".to_owned()];
        assert_eq!(
            synced,
            SyncedWorktrees {
                gone: vec![task.clone()],
                in_doubt: other,
                changed: true,
                ..Default::default()
            }
        );
        assert!(kept.find(&task).is_none() && kept.find("ssh://box/other").is_some());
    }

    /// What is left of `kept` once it is saved and read back.
    fn kept_on_disk(kept: &HostFolders) -> HostFolders {
        let (seen, as_of, synced) = Default::default();
        HostFolders { seen, as_of, synced, ..kept.clone() }
    }

    /// `/task` on `box` was missing from an earlier listing too.
    fn task_is_gone() -> [String; 1] {
        ["ssh://box/task".to_owned()]
    }

    /// `/r` and `/other` on `box` are kept, with what their git lists.
    fn two_repos(first: &HostListing, second: &HostListing) -> HostFolders {
        let mut kept = HostFolders::default();
        for (path, listing) in [("/r", first), ("/other", second)] {
            let repo = serde_json::json!({ "machine": "box", "path": path, "name": "r" });
            kept.add_repo(serde_json::from_value(repo).unwrap());
            kept.sync_worktrees("box", path, listing, &[]);
        }
        kept
    }

    #[test]
    fn an_older_listing_does_not_undo_what_a_newer_one_said() {
        let start = Instant::now();
        let on = |branch| [("/r", Some("main")), ("/task", Some(branch))];
        let other = [("/other", Some("main"))];
        let others = [("/other", Some("main")), ("/task", Some("theirs"))];
        let task = |kept: &HostFolders| {
            let folder = kept.find("ssh://box/task")?;
            Some((folder.repo.clone().unwrap(), folder.branch.clone().unwrap()))
        };
        let is = |repo: &str, branch: &str| Some((repo.to_owned(), branch.to_owned()));
        let first = || two_repos(&listing(start, 0..1, &on("old")), &listing(start, 0..1, &other));

        // Made again on another branch. The older answer is one from before
        // that, or one that git was still at when the newer was asked for.
        for older in [2..3, 2..9] {
            let older = listing(start, older, &on("old"));
            let mut kept = first();
            kept.sync_worktrees("box", "/r", &listing(start, 4..5, &on("new")), &[]);
            assert!(!kept.add_listed("box", "/r", &older));
            assert_eq!(kept.sync_worktrees("box", "/r", &older, &[]), SyncedWorktrees::default());
            assert_eq!(task(&kept), is("/r", "new"));
            // In the order they were asked for, the newer one counts.
            let mut kept = first();
            kept.sync_worktrees("box", "/r", &older, &[]);
            assert!(kept.add_listed("box", "/r", &listing(start, 4..5, &on("new"))));
            assert_eq!(task(&kept), is("/r", "new"));
        }

        // Made again from another repository.
        let mut kept = first();
        kept.add_listed("box", "/other", &listing(start, 4..5, &others));
        assert!(!kept.add_listed("box", "/r", &listing(start, 2..3, &on("old"))));
        assert_eq!(task(&kept), is("/other", "theirs"));
        // It goes back to the first one once a newer answer says so.
        assert!(kept.add_listed("box", "/r", &listing(start, 6..7, &on("old"))));
        assert_eq!(task(&kept), is("/r", "old"));

        // It was the first one's for a while, which was over by the time of
        // that one's newest list: an answer from then does not take it back.
        let mut kept = first();
        kept.add_listed("box", "/other", &listing(start, 2..3, &others));
        let without_it = listing(start, 6..7, &[("/r", Some("main"))]);
        kept.sync_worktrees("box", "/r", &without_it, &[]);
        assert!(!kept.add_listed("box", "/r", &listing(start, 4..5, &on("old"))));
        assert_eq!(task(&kept), is("/other", "theirs"));

        // That one's list does not say whether another repository has it now.
        // An answer that does is used, though it was asked for before that.
        let mut kept = first();
        let synced = kept.sync_worktrees("box", "/r", &without_it, &task_is_gone());
        assert_eq!(synced.gone, ["ssh://box/task"]);
        assert!(kept.add_listed("box", "/other", &listing(start, 4..5, &others)));
        assert_eq!(task(&kept), is("/other", "theirs"));
    }

    /// Two repositories can both list a path: git goes on listing a locked
    /// worktree whose folder is gone. Only being told whose it is moves it.
    #[test]
    fn a_worktree_another_repository_lists_too_stays_until_it_is_handed_over() {
        let start = Instant::now();
        let at = |seconds| start + std::time::Duration::from_secs(seconds);
        let ours = [("/r", None), ("/task", Some("ours"))];
        let theirs = [("/other", None), ("/task", Some("theirs"))];
        let task = |kept: &HostFolders| {
            let folder = kept.find("ssh://box/task").expect("it is kept");
            (folder.repo.clone().unwrap(), folder.branch.clone().unwrap())
        };
        let is = |repo: &str, branch: &str| (repo.to_owned(), branch.to_owned());

        let mut kept = two_repos(&listing(start, 0..1, &ours), &listing(start, 0..1, &theirs[..1]));
        for second in [2, 4] {
            let answer = listing(start, second..second + 1, &theirs);
            let synced = kept.sync_worktrees("box", "/other", &answer, &[]);
            assert_eq!(synced.contested, [("ssh://box/task".to_owned(), "/r".to_owned())]);
            assert!(!synced.changed && synced.in_doubt.is_empty());
            assert_eq!(task(&kept), is("/r", "ours"));
        }
        // An answer from before the newest list of the other one still counts, as
        // that list did not say that it has none. Not one from before its own.
        let to = Some(("/other", Some("theirs")));
        assert!(!kept.hand_over("box", "/r", "/task", to, at(0)));
        assert!(kept.hand_over("box", "/r", "/task", to, at(3)));
        assert_eq!(task(&kept), is("/other", "theirs"));
        // Now it is the first one that lists what is not its own.
        let synced = kept.sync_worktrees("box", "/r", &listing(start, 6..7, &ours), &[]);
        assert_eq!(synced.contested, [("ssh://box/task".to_owned(), "/other".to_owned())]);
        assert_eq!(task(&kept), is("/other", "theirs"));
    }

    /// The host did not say in time whose the worktree at a path is.
    #[test]
    fn a_worktree_nobody_could_tell_about_stays_as_it_is_kept() {
        let start = Instant::now();
        let task = || ListedHostWorktree { path: "/task".into(), branch: Some("old".into()) };
        let unsure = |seconds| HostListing {
            unsure: vec![task()],
            ..listing(start, seconds, &[("/r", None)])
        };
        let ours = [("/r", None), ("/task", Some("ours"))];
        let theirs = [("/other", None), ("/task", Some("theirs"))];
        let kept_as = |kept: &HostFolders| {
            kept.find("ssh://box/task").map(|folder| (folder.repo.clone(), folder.branch.clone()))
        };
        let gone = task_is_gone();

        // This repository's, another's, a plain folder, and none.
        let of_ours = two_repos(&listing(start, 0..1, &ours), &listing(start, 0..1, &theirs[..1]));
        let of_theirs =
            two_repos(&listing(start, 0..1, &ours[..1]), &listing(start, 0..1, &theirs));
        let mut plain = of_ours.clone();
        assert!(plain.hand_over(
            "box",
            "/r",
            "/task",
            None,
            start + std::time::Duration::from_secs(1)
        ));
        let none =
            two_repos(&listing(start, 0..1, &ours[..1]), &listing(start, 0..1, &theirs[..1]));
        for mut kept in [of_ours, of_theirs, plain, none] {
            let before = kept_as(&kept);
            let synced = kept.sync_worktrees("box", "/r", &unsure(2..3), &gone);
            assert_eq!(synced, SyncedWorktrees::default());
            assert!(!kept.add_listed("box", "/r", &unsure(4..5)));
            assert_eq!(kept_as(&kept), before);
        }
        // One that was a link to another before does not get that one's branch.
        let main_only = listing(start, 0..1, &ours[..1]);
        let mut kept = two_repos(&main_only, &listing(start, 0..1, &theirs[..1]));
        let link = LinkedFolder { kept: "/task".into(), path: Some("/w/q".into()) };
        let was_link = HostListing {
            linked: vec![link],
            ..listing(start, 1..2, &[("/r", None), ("/w/q", Some("q"))])
        };
        kept.add("box", "/task");
        kept.sync_worktrees("box", "/r", &was_link, &[]);
        let before = (Some("/r".to_owned()), Some("q".to_owned()));
        assert_eq!(kept_as(&kept), Some(before.clone()));
        let both = HostListing {
            unsure: vec![task()],
            ..listing(start, 3..4, &[("/r", None), ("/w/q", Some("q2"))])
        };
        kept.sync_worktrees("box", "/r", &both, &[]);
        assert_eq!(kept_as(&kept), Some(before));
        let q = kept.find("ssh://box/w/q").expect("it is another one by now");
        assert_eq!(q.branch.as_deref(), Some("q2"));
        // Tempest knows of one it just made.
        let mut made = unsure(2..3);
        made.is_known("/task");
        assert_eq!((made.worktrees.last(), made.unsure.len()), (Some(&task()), 0));
    }

    /// Made again from a repository that is not kept as one: a bare one.
    #[test]
    fn a_worktree_that_becomes_a_plain_folder_outlives_its_repository_s_listing() {
        let start = Instant::now();
        let at = |seconds| start + std::time::Duration::from_secs(seconds);
        let (main, with_task) = ([("/r", None)], [("/r", None), ("/task", Some("task"))]);
        let first = || two_repos(&listing(start, 2..3, &with_task), &listing(start, 0..1, &[]));
        let task = |kept: &HostFolders| {
            let folder = kept.find("ssh://box/task").expect("it is kept");
            (folder.repo.clone(), folder.branch.clone())
        };
        let is_ours = (Some("/r".to_owned()), Some("task".to_owned()));

        let mut kept = first();
        assert!(kept.hand_over("box", "/r", "/task", None, at(4)));
        assert_eq!(task(&kept), (None, None));
        let without_it = listing(start, 5..6, &main);
        let synced = kept.sync_worktrees("box", "/r", &without_it, &task_is_gone());
        assert_eq!(synced, SyncedWorktrees::default());
        assert_eq!(task(&kept), (None, None));
        // An older answer does not take it back; one from since then does.
        assert!(!kept.add_listed("box", "/r", &listing(start, 3..4, &with_task)));
        assert_eq!(task(&kept), (None, None));
        assert!(kept.add_listed("box", "/r", &listing(start, 7..8, &with_task)));
        assert_eq!(task(&kept), is_ours);

        // It says nothing of one that a newer answer has listed since, nor of
        // one that is another repository's or not there.
        let mut kept = first();
        assert!(!kept.hand_over("box", "/r", "/task", None, at(1)));
        assert!(!kept.hand_over("box", "/other", "/task", None, at(4)));
        assert!(!kept.hand_over("box", "/r", "/none", None, at(4)));
        assert_eq!(task(&kept), is_ours);
    }

    #[test]
    fn a_branch_nobody_could_look_up_is_not_taken_from_an_older_listing() {
        let start = Instant::now();
        let at = |seconds| start + std::time::Duration::from_secs(seconds);
        let main = [("/r", Some("main"))];
        let on = |branch| [("/r", Some("main")), ("/task", Some(branch))];
        let branch = |kept: &HostFolders| kept.find("ssh://box/task").unwrap().branch.clone();
        // Listed while its prepare script ran, which then changed the branch.
        let meanwhile = listing(start, 4..5, &on("task"));
        let made = HostListing::of_one_made("/task", at(2), at(8));
        for meanwhile_first in [true, false] {
            let mut kept = two_repos(&listing(start, 0..1, &main), &listing(start, 0..1, &[]));
            let mut both = [&meanwhile, &made];
            if !meanwhile_first {
                both.reverse();
            }
            for listing in both {
                kept.add_listed("box", "/r", listing);
            }
            assert_eq!(branch(&kept), None, "meanwhile first: {meanwhile_first}");
            kept.add_listed("box", "/r", &listing(start, 10..11, &on("elsewhere")));
            assert_eq!(branch(&kept).as_deref(), Some("elsewhere"));
        }
        // It was there when it was made, which does not say that it still is.
        let mut kept = two_repos(&listing(start, 0..1, &main), &listing(start, 0..1, &[]));
        kept.add_listed("box", "/r", &made);
        let synced =
            kept.sync_worktrees("box", "/r", &listing(start, 4..5, &main), &task_is_gone());
        assert_eq!(synced.gone, ["ssh://box/task"]);
    }

    #[test]
    fn an_older_listing_does_not_bring_back_a_worktree_that_is_gone() {
        let start = Instant::now();
        let main = [("/r", Some("main"))];
        let with_task = [("/r", Some("main")), ("/task", Some("task"))];
        let other = [("/other", Some("main"))];
        let is_there = |kept: &HostFolders| kept.find("ssh://box/task").is_some();
        let first = || two_repos(&listing(start, 0..1, &with_task), &listing(start, 0..1, &other));

        // Its machine's git no longer lists it, and an older answer of its
        // repository does not say otherwise.
        let mut kept = first();
        let synced =
            kept.sync_worktrees("box", "/r", &listing(start, 4..5, &main), &task_is_gone());
        assert_eq!(synced.gone, ["ssh://box/task"]);
        assert!(!kept.add_listed("box", "/r", &listing(start, 2..3, &with_task)));
        assert!(!is_there(&kept));
        // It was made and deleted again between two answers.
        kept.sync_worktrees("box", "/r", &listing(start, 8..9, &main), &[]);
        assert!(!kept.add_listed("box", "/r", &listing(start, 6..7, &with_task)));
        assert!(!is_there(&kept));
        // One made since is listed, also by an answer that was asked for while
        // git was still at the one without it.
        kept.sync_worktrees("box", "/r", &listing(start, 10..14, &main), &[]);
        assert!(kept.add_listed("box", "/r", &listing(start, 12..13, &with_task)));
        assert!(is_there(&kept));

        // Taken out of the sidebar here, before it is deleted there. Git was
        // asked just before that, and answers late.
        let just_after = |listing: HostListing| HostListing {
            asked: listing.asked + std::time::Duration::from_nanos(1),
            ..listing
        };
        let mut kept = first();
        kept.remove("ssh://box/task");
        assert!(!kept.add_listed("box", "/r", &just_after(listing(start, 0..60, &with_task))));
        assert!(!is_there(&kept));
        // It could not be deleted: the next answer lists it again.
        let later = Instant::now();
        assert!(kept.add_listed("box", "/r", &listing(later, 1..2, &with_task)));
        assert!(is_there(&kept));

        // Letting go of what was open in one that git said is gone does not
        // hold back the one made in its place, listed before that was done.
        let mut kept = first();
        kept.seen.clear();
        let synced =
            kept.sync_worktrees("box", "/r", &listing(start, 0..1, &main), &task_is_gone());
        assert_eq!(synced.gone, ["ssh://box/task"]);
        kept.remove("ssh://box/task");
        assert!(kept.add_listed("box", "/r", &just_after(listing(start, 0..1, &with_task))));
        assert!(is_there(&kept));
    }

    #[test]
    fn a_moved_clone_keeps_its_main_checkout_by_the_path_it_is_kept_under() {
        let start = Instant::now();
        let repo = |path: &str| HostRepo {
            machine: "box".into(),
            path: path.into(),
            name: "app".into(),
            local_repo: None,
            origin: None,
            managed: false,
        };
        // `/srv/app` was moved to `/data/app`, and a link left in its place.
        // Git lists the main checkout by where the link leads.
        let moved = |seconds| HostListing {
            moved: Some(MovedMain {
                kept: "/srv/app".into(),
                path: "/data/app".into(),
                leads_elsewhere: false,
            }),
            ..listing(start, seconds, &[("/data/app", Some("main")), ("/data/wt/fix", None)])
        };
        let main_of = |kept: &HostFolders| -> Vec<(String, bool)> {
            let repo = kept.repo_at("box", "/srv/app").unwrap();
            let folders = kept.worktrees_of(repo);
            folders.iter().map(|f| (f.path.clone(), kept.is_main_checkout(f))).collect()
        };

        // Kept from before it was moved: it is not gone, and stays the main
        // checkout, with no second one by git's path.
        let mut kept = HostFolders::default();
        kept.add_repo(repo("/srv/app"));
        kept.sync_worktrees("box", "/srv/app", &listing(start, 0..1, &[("/srv/app", None)]), &[]);
        let said_gone = ["ssh://box/srv/app".to_owned()];
        let synced = kept.sync_worktrees("box", "/srv/app", &moved(2..3), &said_gone);
        assert!(synced.gone.is_empty() && synced.in_doubt.is_empty(), "{synced:?}");
        let expected = vec![("/srv/app".to_owned(), true), ("/data/wt/fix".to_owned(), false)];
        assert_eq!(main_of(&kept), expected);
        assert_eq!(kept.find("ssh://box/srv/app").unwrap().branch.as_deref(), Some("main"));
        assert!(kept.find("ssh://box/data/app").is_none());
        // Nor when the listing does not say that git's path is the main one.
        let unsure = HostListing { moved: None, ..moved(4..5) };
        let synced = kept.sync_worktrees("box", "/srv/app", &unsure, &said_gone);
        assert!(synced.gone.is_empty() && synced.in_doubt.is_empty(), "{synced:?}");
        assert!(kept.is_main_checkout(kept.find("ssh://box/srv/app").unwrap()));

        // First listed after it was moved: it is kept by the same path.
        let mut kept = HostFolders::default();
        kept.add_repo(repo("/srv/app"));
        kept.sync_worktrees("box", "/srv/app", &moved(0..1), &[]);
        assert_eq!(main_of(&kept), expected);
        assert_eq!(kept.find("ssh://box/srv/app").unwrap().name, "app");

        // One kept by git's path, by a Tempest that did not tell the two apart,
        // is the main checkout too, and stays without a second.
        let mut kept = HostFolders::default();
        kept.add_repo(repo("/srv/app"));
        kept.add_listed("box", "/srv/app", &HostListing { moved: None, ..moved(0..1) });
        let synced = kept.sync_worktrees("box", "/srv/app", &moved(2..3), &said_gone);
        assert!(synced.gone.is_empty() && synced.in_doubt.is_empty(), "{synced:?}");
        // That it is the main one is news, though the folders are as they were.
        assert!(synced.changed);
        assert!(!kept.sync_worktrees("box", "/srv/app", &moved(3..4), &said_gone).changed);
        assert_eq!(
            main_of(&kept),
            vec![("/data/app".to_owned(), true), ("/data/wt/fix".to_owned(), false)]
        );
        // Git's own path is what it is kept by, for whoever has that one.
        let last = moved(3..4);
        assert_eq!(kept.kept_path_of("box", "/srv/app", &last, "/data/app"), "/data/app");
        // Not when git no longer says the link leads there.
        kept.sync_worktrees("box", "/srv/app", &listing(start, 4..5, &[("/srv/app", None)]), &[]);
        let legacy = kept.find("ssh://box/data/app").unwrap();
        assert!(!kept.is_main_checkout(legacy));

        // `/srv/app` was made a link to a worktree of the clone instead. That
        // worktree is no main checkout, and the one git calls that is.
        let mut kept = HostFolders::default();
        kept.add_repo(repo("/srv/app"));
        let mut elsewhere = moved(0..1);
        elsewhere.moved.as_mut().unwrap().leads_elsewhere = true;
        kept.sync_worktrees("box", "/srv/app", &elsewhere, &[]);
        assert_eq!(main_of(&kept), [("/data/app".into(), true), ("/data/wt/fix".into(), false)]);

        // A repository kept by git's path is not changed by the link to it.
        let mut kept = HostFolders::default();
        kept.add_repo(repo("/data/app"));
        kept.sync_worktrees("box", "/data/app", &moved(0..1), &[]);
        let paths: Vec<&str> = kept.folders.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["/data/app", "/data/wt/fix"]);
        assert!(kept.is_main_checkout(&kept.folders[0]));
    }

    #[test]
    fn a_worktree_is_kept_by_the_path_that_leads_to_it() {
        let start = Instant::now();
        let with = |links: &[(&str, Option<&str>)], listing: HostListing| HostListing {
            linked: links
                .iter()
                .map(|(kept, path)| LinkedFolder {
                    kept: (*kept).into(),
                    path: path.map(str::to_owned),
                })
                .collect(),
            ..listing
        };
        let two_repos = || {
            let mut kept = HostFolders::default();
            for path in ["/a", "/b"] {
                let repo = serde_json::json!({ "machine": "box", "path": path, "name": "r" });
                kept.add_repo(serde_json::from_value(repo).unwrap());
            }
            let first = listing(start, 0..1, &[("/a", None), ("/work/task", Some("old"))]);
            kept.sync_worktrees("box", "/a", &first, &[]);
            kept.sync_worktrees("box", "/b", &listing(start, 0..1, &[("/b", None)]), &[]);
            kept
        };
        let shown = |kept: &HostFolders| -> Vec<(String, Option<String>, Option<String>)> {
            let folders = kept.folders.iter().filter(|folder| !folder.is_main_checkout());
            folders.map(|f| (f.path.clone(), f.repo.clone(), f.branch.clone())).collect()
        };
        let one = |path: &str, repo: Option<&str>, branch: Option<&str>| {
            (path.to_owned(), repo.map(str::to_owned), branch.map(str::to_owned))
        };
        let gone = ["ssh://box/work/task".to_owned()];
        let link = [("/work/task", Some("/data/work/task"))];
        let of_a = |seconds| listing(start, seconds, &[("/a", None), ("/data/work/task", None)]);

        // `/work` was moved to `/data/work`, and a link left in its place.
        let mut kept = two_repos();
        let synced = kept.sync_worktrees("box", "/a", &with(&link, of_a(2..3)), &gone);
        assert!(synced.gone.is_empty() && synced.in_doubt.is_empty(), "{synced:?}");
        assert_eq!(shown(&kept), [one("/work/task", Some("/a"), None)]);
        // Known from then on, when a listing does not tell.
        let synced = kept.sync_worktrees("box", "/a", &of_a(4..5), &gone);
        assert_eq!(synced, SyncedWorktrees::default());
        assert_eq!(shown(&kept).len(), 1);
        let last = of_a(4..5);
        assert_eq!(kept.kept_path_of("box", "/a", &last, "/data/work/task"), "/work/task");
        // Until one says that it leads there no more.
        let apart = with(&[("/work/task", None)], of_a(6..7));
        assert_eq!(kept.sync_worktrees("box", "/a", &apart, &gone).gone, gone);
        kept.sync_worktrees("box", "/a", &of_a(8..9), &[]);
        assert_eq!(shown(&kept), [one("/data/work/task", Some("/a"), None)]);

        // Made again there from another repository: it is that one's.
        let of_b = |seconds| {
            let worktrees = [("/b", None), ("/data/work/task", Some("new"))];
            with(&link, listing(start, seconds, &worktrees))
        };
        let mut kept = two_repos();
        let contested = [(gone[0].clone(), "/a".to_owned())];
        let synced = kept.sync_worktrees("box", "/b", &of_b(2..3), &[]);
        assert_eq!((synced.changed, synced.contested.as_slice()), (false, &contested[..]));
        assert!(kept.add_listed("box", "/b", &of_b(4..5)));
        assert_eq!(shown(&kept), [one("/work/task", Some("/b"), Some("new"))]);

        // That one had it already by git's path: there is no second worktree,
        // but what is open by the other path stays.
        let mut kept = two_repos();
        let by_git = with(&[], of_b(2..3));
        kept.sync_worktrees("box", "/b", &by_git, &[]);
        assert_eq!(kept.sync_worktrees("box", "/b", &of_b(4..5), &[]).contested, contested);
        assert!(kept.hand_over(
            "box",
            "/a",
            "/work/task",
            None,
            start + std::time::Duration::from_secs(5)
        ));
        let only_main = listing(start, 6..7, &[("/a", None)]);
        assert_eq!(kept.sync_worktrees("box", "/a", &only_main, &gone).gone, [""; 0]);
        let both = [one("/work/task", None, None), one("/data/work/task", Some("/b"), Some("new"))];
        assert_eq!(shown(&kept), both);
        assert!(!kept.sync_worktrees("box", "/b", &of_b(8..9), &[]).changed);

        // Asked about another only, what is known of this one still counts.
        let mut kept = two_repos();
        let two = |links: &[(&str, Option<&str>)], seconds, paths: &[&str]| {
            let paths: Vec<_> = paths.iter().map(|path| (*path, None)).collect();
            with(links, listing(start, seconds, &paths))
        };
        let both = [link[0], ("/work/other", Some("/data/work/other"))];
        kept.sync_worktrees(
            "box",
            "/a",
            &two(&[], 2..3, &["/a", "/work/task", "/work/other"]),
            &[],
        );
        let moved = two(&both, 4..5, &["/a", "/data/work/task", "/data/work/other"]);
        assert!(!kept.sync_worktrees("box", "/a", &moved, &[]).changed);
        let other = ["ssh://box/work/other".to_owned()];
        let without = two(&[("/work/other", None)], 6..7, &["/a", "/data/work/task"]);
        assert_eq!(kept.sync_worktrees("box", "/a", &without, &other).gone, other);
        assert_eq!(shown(&kept), [one("/work/task", Some("/a"), None)]);
        // Taken out, an older answer does not list it by git's path either.
        kept.remove(&gone[0]);
        let before = HostListing { asked: start, ..of_a(8..9) };
        kept.add_listed("box", "/a", &before);
        assert_eq!(shown(&kept), []);

        // Listed first by an answer that did not tell of the link: the one added
        // by git's path makes way, unless something goes by that path.
        let by_git = "ssh://box/data/work/task";
        for is_used in [false, true] {
            let mut kept = two_repos();
            assert_eq!(kept.sync_worktrees("box", "/a", &of_a(2..3), &[]).in_doubt, gone);
            assert_eq!(shown(&kept).len(), 2);
            let told = with(&link, of_a(4..5));
            let settled = kept.settle_linked("box", "/a", &told, |path| is_used && path == by_git);
            assert_eq!(settled, !is_used);
            assert_eq!(kept.sync_worktrees("box", "/a", &told, &gone).gone, [""; 0]);
            let expected = match is_used {
                false => vec![one("/work/task", Some("/a"), None)],
                true => {
                    vec![one("/work/task", None, None), one("/data/work/task", Some("/a"), None)]
                }
            };
            assert_eq!(shown(&kept), expected);
        }
        // Deleting it failed: it is back by the path it was kept by.
        let mut kept = two_repos();
        let told = with(&link, of_a(2..3));
        kept.sync_worktrees("box", "/a", &told, &[]);
        let folder = kept.find(&gone[0]).unwrap().clone();
        kept.remove(&gone[0]);
        kept.put_back(folder, "/data/work/task");
        kept.sync_worktrees("box", "/a", &of_a(100..101), &[]);
        assert_eq!(shown(&kept), [one("/work/task", Some("/a"), None)]);
        // Moved back, and another made where it was: they are two.
        let two = [("/a", None), ("/work/task", None), ("/data/work/task", None)];
        kept.sync_worktrees("box", "/a", &listing(start, 102..103, &two), &[]);
        assert_eq!(shown(&kept).len(), 2);
        // But one when git lists it by the old path only as an old record.
        let mut kept = two_repos();
        let record = [("/a", None), ("/work/task", Some("old")), ("/data/work/task", Some("new"))];
        kept.sync_worktrees("box", "/a", &with(&link, listing(start, 2..3, &record)), &[]);
        assert_eq!(shown(&kept), [one("/work/task", Some("/a"), Some("new"))]);

        // An agent was started by git's path before it was listed.
        let mut kept = two_repos();
        let told = with(&link, of_a(2..3));
        assert!(kept.settle_linked("box", "/a", &told, |path| path == by_git));
        kept.sync_worktrees("box", "/a", &told, &[]);
        assert_eq!(kept.find(by_git).unwrap().repo.as_deref(), Some("/a"));
        assert_eq!(kept.find(&gone[0]).unwrap().repo, None);
    }

    #[test]
    fn a_repository_on_a_host_keeps_its_worktrees_as_folders() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().to_path_buf());
        let mut kept = HostFolders::default();
        // A plain folder, added before the repository was known.
        kept.add("box", "/srv/app");
        kept.add("box", "/srv/notes");
        let repo = HostRepo {
            machine: "box".into(),
            path: "/srv/app".into(),
            name: "app".into(),
            local_repo: Some("/Users/me/code/app".into()),
            origin: RemoteId::of("git@example.com:team/app.git"),
            managed: false,
        };
        assert!(kept.add_repo(repo.clone()).is_some());
        // Each listing is asked for after the one before was answered.
        let start = Instant::now();
        let asked = std::cell::Cell::new(0);
        let listed = |paths: &[(&str, Option<&str>)]| {
            asked.set(asked.get() + 2);
            listing(start, asked.get()..asked.get() + 1, paths)
        };
        let first = listed(&[("/srv/wt/fix", Some("fix")), ("/srv/app", Some("main"))]);
        let changed = SyncedWorktrees { changed: true, ..Default::default() };
        assert_eq!(kept.sync_worktrees("box", "/srv/app", &first, &[]), changed);
        let repo = kept.repo_at("box", "/srv/app").unwrap().clone();
        let names: Vec<(&str, Option<&str>, bool)> = kept
            .worktrees_of(&repo)
            .iter()
            .map(|folder| {
                (folder.name.as_str(), folder.branch.as_deref(), folder.is_main_checkout())
            })
            .collect();
        // The main checkout first, and the folder that was there is the same one.
        assert_eq!(names, vec![("app", Some("main"), true), ("fix", Some("fix"), false)]);
        assert_eq!(kept.folders.len(), 3);
        assert_eq!(kept.repo_of("ssh://box/srv/wt/fix").map(|r| r.path.as_str()), Some("/srv/app"));
        assert_eq!(kept.repo_of("ssh://box/srv/notes"), None);
        assert_eq!(kept.repos_linked_to("/Users/me/code/app").count(), 1);

        // Asked again with nothing new: nothing changes.
        let same = listed(&[("/srv/app", Some("main")), ("/srv/wt/fix", Some("fix"))]);
        let unchanged = SyncedWorktrees::default();
        assert_eq!(kept.sync_worktrees("box", "/srv/app", &same, &[]), unchanged);
        // A worktree removed there leaves; a branch changed there is seen.
        let next = listed(&[("/srv/app", Some("next"))]);
        let fix = ["ssh://box/srv/wt/fix".to_owned()];
        let synced = kept.sync_worktrees("box", "/srv/app", &next, &fix);
        assert_eq!(synced, SyncedWorktrees { gone: fix.to_vec(), ..changed });
        // A repository that is not kept is not synced.
        assert_eq!(kept.sync_worktrees("box", "/srv/other", &same, &fix), unchanged);

        // Read back as written; adding the same repository again keeps its link.
        kept.save(&paths).unwrap();
        assert_eq!(HostFolders::load(&paths), kept_on_disk(&kept));
        kept.add_repo(HostRepo { local_repo: None, origin: None, managed: true, ..repo.clone() });
        let again = kept.repo_at("box", "/srv/app").unwrap();
        assert_eq!(again.local_repo.as_deref(), Some("/Users/me/code/app"));
        assert!(again.managed && again.origin.is_some());
        // A later worktree in it did not make it, which does not make it another.
        kept.add_repo(repo.clone());
        kept.saw_remote("box", "/srv/app", repo.origin.as_ref());
        assert!(kept.repo_at("box", "/srv/app").unwrap().managed);
        // What is found at its path does not say that it is the one linked.
        let other = RemoteId::of("git@example.com:team/other.git");
        kept.add_repo(HostRepo { local_repo: None, origin: other, ..repo.clone() });
        let there = kept.repo_at("box", "/srv/app").unwrap();
        assert_eq!((&there.origin, there.managed), (&repo.origin, false));
        // Nor is one without a remote the one that Tempest made.
        kept.add_repo(HostRepo { managed: true, ..repo.clone() });
        assert!(kept.repo_at("box", "/srv/app").unwrap().managed);
        kept.saw_remote("box", "/srv/app", None);
        let there = kept.repo_at("box", "/srv/app").unwrap();
        assert_eq!((&there.origin, there.managed), (&repo.origin, false));
        // Its remote can be changed there to one that is only on that machine.
        let url = Some("https://example.com/team/app");
        assert!(kept.repo_for("box", "/elsewhere", url).is_some());
        let local = Some(RemoteId::of_clone("/srv/git/other.git"));
        kept.add_repo(HostRepo { origin: local, ..repo.clone() });
        assert_eq!(kept.repo_for("box", "/elsewhere", url), None);
        assert_eq!(kept.repo_for("box", "/elsewhere", Some("/srv/git/other.git")), None);

        // Whether a host takes work is off until said, and goes with the machine.
        assert!(!kept.takes_work("box"));
        kept.set_takes_work("box", true);
        assert!(kept.takes_work("box"));
        kept.set_takes_work("box", false);
        assert!(kept.host_settings.is_empty());
        kept.set_takes_work("box", true);

        // Agent port forwarding is allowed by default, can be disabled per host,
        // survives save/load, and resets when re-enabled or when the host leaves.
        assert!(kept.allows_agent_port_forwards("box"));
        kept.set_allow_agent_port_forwards("box", false);
        assert!(!kept.allows_agent_port_forwards("box"));
        kept.save(&paths).unwrap();
        assert!(!HostFolders::load(&paths).allows_agent_port_forwards("box"));
        kept.set_allow_agent_port_forwards("box", true);
        assert!(kept.allows_agent_port_forwards("box"));
        kept.set_allow_agent_port_forwards("box", false);

        assert!(kept.unlink_local_repo("/Users/me/code/app"));
        assert_eq!(kept.repos_linked_to("/Users/me/code/app").count(), 0);
        assert_eq!(kept.remove_repo("box", "/srv/app"), vec!["ssh://box/srv/app".to_owned()]);
        assert_eq!(kept.folders.len(), 1);
        kept.remove_machine("box");
        assert!(
            kept.folders.is_empty()
                && kept.repos.is_empty()
                && !kept.takes_work("box")
                && kept.allows_agent_port_forwards("box")
        );

        // A worktree whose repository is not in the file is a plain folder.
        std::fs::write(
            dir.path().join("hosts.json"),
            r#"{"folders":[{"machine":"box","path":"/srv/wt/x","name":"x","repo":"/srv/app"}]}"#,
        )
        .unwrap();
        assert_eq!(HostFolders::load(&paths).folders[0].repo, None);
    }

    #[test]
    fn every_clone_of_a_repository_on_a_host_is_offered_the_linked_first() {
        let mut kept = HostFolders::default();
        let clone = |machine: &str, path: &str, local_repo: Option<&str>, origin: &str| HostRepo {
            machine: machine.into(),
            path: path.into(),
            name: "app".into(),
            local_repo: local_repo.map(str::to_owned),
            origin: RemoteId::of(origin),
            managed: false,
        };
        let (app, other) = ("git@example.com:team/app.git", "git@example.com:team/other.git");
        kept.add_repo(clone("box", "/srv/first", None, app));
        kept.add_repo(clone("box", "/srv/other", None, other));
        kept.add_repo(clone("box", "/srv/second", Some("/Users/me/code/app"), other));
        kept.add_repo(clone("box", "/srv/third", None, app));
        kept.add_repo(clone("vps", "/srv/app", Some("/Users/me/code/app"), app));
        let paths = |local_repo: &str, origin: Option<&str>| {
            kept.repos_for("box", local_repo, origin)
                .into_iter()
                .map(|repo| repo.path.as_str())
                .collect::<Vec<_>>()
        };
        let here = "/Users/me/code/app";
        assert_eq!(paths(here, Some(app)), ["/srv/second", "/srv/first", "/srv/third"]);
        assert_eq!(paths(here, None), ["/srv/second"]);
        assert_eq!(paths("/elsewhere", Some(app)), ["/srv/first", "/srv/third"]);
        assert_eq!(paths("/elsewhere", Some("https://example.com/team/app")).len(), 2);
        assert!(paths("/elsewhere", None).is_empty());
        let mut again = kept.clone();
        again.prefer_repo("box", "/srv/third");
        again.prefer_repo("box", "/srv/not-kept");
        let by_origin = again.repos_for("box", "/elsewhere", Some(app));
        let by_origin: Vec<_> = by_origin.iter().map(|repo| repo.path.as_str()).collect();
        assert_eq!(by_origin, ["/srv/third", "/srv/first"]);
        // The one preferred is the first of them.
        assert_eq!(kept.repo_for("box", here, Some(app)).unwrap().path, "/srv/second");
        assert_eq!(kept.repo_for("box", "/elsewhere", Some(app)).unwrap().path, "/srv/first");
    }

    #[test]
    fn addresses_of_remotes_are_taken_out_of_a_file_that_has_them() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let file = dir.path().join("hosts.json");
        let read = || std::fs::read_to_string(&file).unwrap();
        let repo = |path: &str, origin: &str| serde_json::json!({ "machine": "box", "path": path, "name": "app", "origin": origin });
        // An address can look like anything, an id too.
        let digits = format!("sha256:{}", "0123456789abcdef".repeat(4));
        let saved = serde_json::json!({
            "folders": [{ "machine": "box", "path": "/srv/app", "name": "app", "repo": "/srv/app" }],
            "repos": [
                repo("/srv/app", "https://build:s3cret@forge.test/team/app.git"),
                repo("/srv/other", "https://forge.test/s3cret/team/other.git?token=s3cret"),
                repo("/srv/local", "/srv/git/s3cret.git"),
                repo("/srv/digits", &digits),
            ],
            "clientId": "0123456789ab",
            "hostSettings": { "box": { "takesWork": true } },
        });
        std::fs::write(&file, saved.to_string()).unwrap();

        // Whoever only reads it leaves it as it is.
        let loaded = HostFolders::load(&paths);
        assert_eq!(read(), saved.to_string());
        assert_eq!(HostFolders::load_to_keep(&paths), loaded);
        let cleaned = read();
        assert!(!cleaned.contains("s3cret") && !cleaned.contains("forge.test"), "{cleaned}");
        assert!(!cleaned.contains("origin") && !cleaned.contains(&digits), "{cleaned}");
        assert_eq!(HostFolders::load(&paths), loaded);
        assert_eq!(loaded.client_id.as_deref(), Some("0123456789ab"));
        assert!(loaded.takes_work("box") && loaded.folders[0].is_main_checkout());

        // A repository here is still matched, whatever form its address has.
        let found = |origin: &str| {
            loaded.repo_for("box", "/here", Some(origin)).map(|repo| repo.path.as_str())
        };
        assert_eq!(found("git@forge.test:team/app.git"), Some("/srv/app"));
        assert_eq!(found(&digits), Some("/srv/digits"));
        assert_eq!(found("https://forge.test/team/other.git"), None);
        assert_eq!(
            found("https://forge.test/s3cret/team/other.git?token=s3cret"),
            Some("/srv/other")
        );
        // One without an id is not that of an address that has none either.
        assert_eq!(found("/srv/git/s3cret.git"), None);

        // Two paths on the machine are two repositories. An empty id was once
        // saved for all of them, and says nothing.
        let on_record = |path: &str| loaded.repo_at("box", path).unwrap().origin.clone();
        assert_eq!(on_record("/srv/local"), Some(RemoteId::of_clone("/srv/git/s3cret.git")));
        assert_ne!(on_record("/srv/local"), Some(RemoteId::of_clone("/srv/git/other.git")));
        let empty = r#"{"repos":[{"machine":"box","path":"/r","name":"r","remoteId":""}]}"#;
        std::fs::write(&file, empty).unwrap();
        assert_eq!(HostFolders::load(&paths).repo_at("box", "/r").unwrap().origin, None);

        // With none in it, or when it cannot be understood, it is not written.
        for text in [cleaned.replace("  ", " "), r#"{"repos":[{"origin":"a@b:c"}]}"#.to_owned()] {
            std::fs::write(&file, &text).unwrap();
            HostFolders::load_to_keep(&paths);
            assert_eq!(read(), text);
        }
    }

    #[test]
    fn host_agent_command_wraps_omlx_for_supported_harnesses() {
        let omlx_cfg = crate::config::OmlxConfig {
            host: Some("127.0.0.1".into()),
            port: Some(8000),
            model: Some("qwen3-coder".into()),
        };

        let inner = |cmd: Vec<String>| -> String { cmd.last().unwrap().replace("'\\''", "'") };

        // Claude with oMLX
        let claude = inner(
            host_agent_command(&HostAgentSpec {
                kind: "claude",
                omlx_binary: Some("/usr/local/bin/omlx-cli"),
                omlx_config: Some(&omlx_cfg),
                omlx_args: &["--verbose".to_owned()],
                prompt: Some("fix tests"),
                ..Default::default()
            })
            .expect("claude oMLX host command"),
        );
        assert!(
            claude.contains(
                "'/usr/local/bin/omlx-cli' 'launch' 'claude' '--host' '127.0.0.1' '--port' '8000' '--model' 'qwen3-coder' '--verbose' '--'"
            ),
            "{claude}"
        );
        assert!(claude.contains("'fix tests'"), "{claude}");

        // Pi with oMLX strips conflicting `--model` / `--provider` from `configured`
        // while keeping `--name -migration` intact.
        let pi_extra = vec![
            "--model".to_owned(),
            "anthropic/claude".to_owned(),
            "--provider=anthropic".to_owned(),
            "--name".to_owned(),
            "-migration".to_owned(),
            "--verbose".to_owned(),
        ];
        let pi = inner(
            host_agent_command(&HostAgentSpec {
                kind: "pi",
                configured: &pi_extra,
                omlx_binary: Some("/usr/local/bin/omlx-cli"),
                omlx_config: Some(&omlx_cfg),
                ..Default::default()
            })
            .expect("pi oMLX host command"),
        );
        let after_sep = pi.split_once(" '--' ").unwrap().1;
        assert!(after_sep.contains("'--name' '-migration' '--verbose'"), "{pi}");
        assert!(!after_sep.contains("anthropic"), "{pi}");

        // Codex and Vibe are supported; Antigravity is refused.
        assert!(
            host_agent_command(&HostAgentSpec {
                kind: "codex",
                omlx_binary: Some("/usr/local/bin/omlx-cli"),
                ..Default::default()
            })
            .is_some()
        );
        assert!(
            host_agent_command(&HostAgentSpec {
                kind: "vibe",
                omlx_binary: Some("/usr/local/bin/omlx-cli"),
                ..Default::default()
            })
            .is_some()
        );
        assert!(
            host_agent_command(&HostAgentSpec {
                kind: "antigravity",
                omlx_binary: Some("/usr/local/bin/omlx-cli"),
                ..Default::default()
            })
            .is_none()
        );

        // Remote oMLX probe runs through the login shell and rejects newline-bearing paths.
        let argv = remote_omlx_probe_argv();
        assert_eq!(argv[0], "/bin/sh");
        assert_eq!(argv[1], "-c");
        assert!(argv[2].contains("\"${SHELL:-/bin/sh}\" -l -c"), "{argv:?}");
        assert_eq!(
            parse_remote_omlx_probe_output(
                "Welcome to box\n\nTEMPEST_OMLX_BEGIN\n/opt/custom/bin/omlx-cli\nTEMPEST_OMLX_END\n"
            )
            .as_deref(),
            Some("/opt/custom/bin/omlx-cli")
        );
        assert_eq!(
            parse_remote_omlx_probe_output(
                "TEMPEST_OMLX_BEGIN\n\nTEMPEST_OMLX_BEGIN\n/opt/custom/bin/omlx-cli\nTEMPEST_OMLX_END\n"
            )
            .as_deref(),
            Some("/opt/custom/bin/omlx-cli"),
            "last marker frame must win over a login banner beginning with the marker"
        );
        assert_eq!(
            parse_remote_omlx_probe_output(
                "\nTEMPEST_OMLX_BEGIN\n/opt/Local\nTools/omlx-cli\nTEMPEST_OMLX_END\n"
            ),
            None,
            "path containing a literal newline must be rejected, not truncated"
        );
        assert_eq!(
            parse_remote_omlx_probe_output(
                "\nTEMPEST_OMLX_BEGIN\nrelative/omlx\nTEMPEST_OMLX_END\n"
            ),
            None
        );
    }

    #[test]
    fn a_path_on_a_windows_host_keeps_its_drive() {
        let path = host_path("box", "C:/Users/me").unwrap();
        assert_eq!(path, "ssh://box/C:/Users/me");
        assert_eq!(parse_host_path(&path), Some(("box", "C:/Users/me")));
        assert_eq!(join_host_path(&path, "a.txt"), "ssh://box/C:/Users/me/a.txt");
        assert_eq!(host_relative_path(&path, "ssh://box/C:/Users/me/a/b"), Some("a/b"));
        assert_eq!(host_relative_path("ssh://box/C:/", &path), Some("Users/me"));
        assert_eq!(host_parent_dir(&path).as_deref(), Some("ssh://box/C:/Users"));
        assert_eq!(host_parent_dir("ssh://box/C:/Users").as_deref(), Some("ssh://box/C:/"));
        assert_eq!(host_parent_dir("ssh://box/C:/"), None);
        // One that would be read as another, or is relative to a drive.
        for other in ["/C:/Users", "C:", "C:Users", "C:\\Users", "relative"] {
            assert_eq!(host_path("box", other), None, "{other}");
        }
        assert_eq!(host_path("box", "/c/Users").as_deref(), Some("ssh://box/c/Users"));

        assert_eq!(typed_path_there("c:\\Users\\me\\"), "C:/Users/me/");
        assert_eq!(typed_path_there("/srv/a\\b"), "/srv/a\\b");
        assert_eq!(typed_path_there("//srv/a\\b"), "//srv/a\\b");
        assert_eq!(typed_path_there(r"\\server\share\App"), "//server/share/App");
        assert_eq!(typed_path_there(r"\\server\share\App\"), "//server/share/App/");
        assert_eq!(typed_path_there(r"\\server\share"), "//server/share");
        assert_eq!(typed_path_there(r"\\server\share\"), "//server/share/");
        assert_eq!(typed_path_there(r"\\server\share/App"), "//server/share/App");
        assert_eq!(typed_path_there(r"\\wsl$\Ubuntu\home\me"), "//wsl$/Ubuntu/home/me");
        for not_a_share in [
            r"\\",
            r"\\server",
            r"\\server\",
            r"\\\server\share",
            r"\\/server/share",
            r"\\server\\share",
            r"\\.\share",
            r"\\server\.",
            r"\\server\..",
        ] {
            assert_eq!(typed_path_there(not_a_share), not_a_share, "{not_a_share}");
            assert!(!is_windows_only_path(not_a_share), "{not_a_share}");
        }
        assert!(is_windows_only_path(r"c:\Users\me"));
        assert!(is_windows_only_path("C:/Users/me"));
        assert!(is_windows_only_path(r"\\server\share\App"));
        assert!(is_windows_only_path(r"\\server\share"));
        assert!(!is_windows_only_path("//server/share/App"));
        assert!(!is_windows_only_path(r"/srv/a\b"));
        assert!(!is_windows_only_path(r"//srv/a\b"));

        let mut folders = HostFolders::default();
        assert_eq!(folders.add("box", "C:/src/app/").as_deref(), Some("ssh://box/C:/src/app"));
        assert_eq!(folders.add("box", "D:/").as_deref(), Some("ssh://box/D:/"));
        assert_eq!(folders.find("ssh://box/C:/src/app").unwrap().name, "app");

        assert_eq!(folder_query("C:/Us"), Some(("C:/".to_owned(), "Us")));
        assert_eq!(folder_query("C:/Users/"), Some(("C:/Users".to_owned(), "")));
        assert_eq!(folder_query("C:"), None);
        assert_eq!(folder_query("//"), None);
        assert_eq!(folder_query("//server"), None);
        assert_eq!(folder_query("//server/"), None);
        assert_eq!(folder_query("//server/share"), None);
        assert_eq!(folder_query("//server//share/App"), None);
        assert_eq!(folder_query("//server/share/"), Some(("//server/share".to_owned(), "")));
        assert_eq!(folder_query("//server/share//"), Some(("//server/share".to_owned(), "")));
        assert_eq!(folder_query("//server/share/Ap"), Some(("//server/share".to_owned(), "Ap")));
        assert_eq!(
            folder_query("//server/share/App/"),
            Some(("//server/share/App".to_owned(), ""))
        );
        let names = ["Users".to_owned(), "Windows".to_owned()];
        assert_eq!(complete_folder("C:/U", &names).as_deref(), Some("C:/Users/"));
        let share_names = ["App".to_owned(), "Api".to_owned()];
        assert_eq!(
            complete_folder("//server/share/a", &share_names).as_deref(),
            Some("//server/share/Ap")
        );
        assert_eq!(
            complete_folder("//server/share/App", &share_names).as_deref(),
            Some("//server/share/App/")
        );
        assert_eq!(complete_folder("//server/share", &share_names), None);
    }

    #[test]
    fn the_paths_of_gits_own_shell_are_told_from_those_of_windows() {
        assert!(["/c/Users/me", "/tmp", "/"].into_iter().all(is_git_shell_path));
        assert!(!["C:/Users/me", "//server/share"].into_iter().any(is_git_shell_path));
    }

    /// What [`find_folder_line`] finds in `home`, on a machine whose `uname`
    /// says `system`; none if there is no folder.
    fn found_in(home: &Path, system: &str, path: &str, alike: &[&str]) -> Option<String> {
        found_after(home, &format!("uname() {{ echo {system}; }}"), path, alike, false)
    }

    /// The same in a shell that has run `first`.
    fn found_after(
        home: &Path,
        first: &str,
        path: &str,
        alike: &[&str],
        windows_only: bool,
    ) -> Option<String> {
        let alike: Vec<String> = alike.iter().map(|path| path.to_string()).collect();
        let line = format!("{first}\n{}", find_folder_line(path, &alike, windows_only));
        let mut shell = std::process::Command::new("/bin/sh");
        for locale in ["LANG", "LC_ALL", "LC_CTYPE"] {
            shell.env_remove(locale);
        }
        let ran = shell.args(["-c", &line]).current_dir(home).output().unwrap();
        let printed = String::from_utf8(ran.stdout).unwrap();
        ran.status.success().then(|| super::found_folder(path, &printed))
    }

    const WINDOWS_UNAME: &str = "MINGW64_NT-10.0-26100";

    #[test]
    fn a_drive_is_no_full_path_where_there_are_none() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("C:/a b")).unwrap();
        let is_there =
            |system: &str, path: &str| found_in(home.path(), system, path, &[]).is_some();
        assert!(!is_there("Linux", "C:/a b") && !is_there("Darwin", "C:/a b"));
        assert!(is_there(WINDOWS_UNAME, "C:/a b"));
        assert!(!is_there(WINDOWS_UNAME, "C:/other"));
        assert!(is_there("Linux", "/") && !is_there("Linux", "/no/such"));
    }

    #[test]
    fn a_folder_on_a_drive_goes_by_the_capitals_it_has_there() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        for folder in ["Users/Me/My [App]", "Users/Me/.Config", "Users/Zoë/É", "Users/Other"] {
            std::fs::create_dir_all(home.path().join("C:").join(folder)).unwrap();
        }
        std::fs::create_dir(home.path().join("D:")).unwrap();
        // Another name for a folder is not one to change to.
        std::os::unix::fs::symlink("Users", home.path().join("C:/A link")).unwrap();
        let find = |path: &str, alike: &[&str]| found_in(home.path(), WINDOWS_UNAME, path, alike);
        for exact in ["C:/Users/Me/My [App]", "C:/A link/Me", "C:/", "D:/"] {
            assert_eq!(find(exact, &[]).as_deref(), Some(exact));
        }
        if !home.path().join("C:/users").exists() {
            // This disk tells capitals apart, as a folder on Windows can.
            assert_eq!(find("C:/users/Me", &[]), None);
            return;
        }
        for (typed, there) in [
            ("C:/users/ME/my [aPP]", "C:/Users/Me/My [App]"),
            ("C:/USERS//me/./.config/", "C:/Users/Me/.Config"),
            ("C:/a LINK/me", "C:/A link/Me"),
            ("C:/users/ZOË/é", "C:/Users/Zoë/É"),
        ] {
            assert_eq!(find(typed, &[]).as_deref(), Some(there), "{typed}");
        }
        assert_eq!(find("C:/users/you", &[]), None);

        // One that was added in other capitals keeps the path it has.
        let kept = "C:/users/me";
        assert_eq!(find("C:/Users/Me", &[kept]).as_deref(), Some(kept));
        assert_eq!(find("C:/Users/Me", &["C:/gone", kept]).as_deref(), Some(kept));
        let another = "C:/Users/Other";
        assert_eq!(find("C:/users/me", &[another]).as_deref(), Some("C:/Users/Me"));
        assert_eq!(find("D:/", &["D:/"]).as_deref(), Some("D:/"));

        // Names that may not be listed stay as they were typed.
        let users = home.path().join("C:/Users");
        let allow = |mode| {
            std::fs::set_permissions(&users, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        allow(0o311);
        let hidden = find("C:/users/me/.config", &[]);
        allow(0o755);
        assert_eq!(hidden.as_deref(), Some("C:/Users/me/.Config"));
    }

    #[test]
    fn a_folder_on_a_share_goes_by_the_capitals_it_has_there() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        for folder in ["Src/My [App]", "Src/Zoë", "Src/Other"] {
            std::fs::create_dir_all(home.path().join(folder)).unwrap();
        }
        // `//` is `/` here, so the first two folders of this one's path stand in
        // for a server and a share.
        let share = format!("/{}", home.path().display());
        let at = |path: &str| format!("{share}/{path}");
        let find = |path: &str, alike: &[&str]| found_in(home.path(), WINDOWS_UNAME, path, alike);
        let app = at("Src/My [App]");
        assert_eq!(find(&app, &[]), Some(app.clone()));
        assert_eq!(find(&at("Src/none"), &[]), None);
        let twice = at("Src//Other/.");
        assert_eq!(find(&twice, &[]), Some(at("Src/Other")));
        // Where Windows does not run it stays as it was typed.
        for system in ["Linux", "Darwin"] {
            assert_eq!(found_in(home.path(), system, &twice, &[&app]), Some(twice.clone()));
            assert_eq!(found_in(home.path(), system, &at("Src/none"), &[]), None);
        }
        // Nor is it replaced by what else is printed there.
        let greets = format!("uname() {{ echo Linux; }}; echo '{}/'", at("SRC/other"));
        assert_eq!(found_after(home.path(), &greets, &twice, &[], false), Some(twice.clone()));
        // A share typed with backslashes is a full path on Windows only, even
        // when `//…` names an existing folder on Linux or macOS.
        for system in ["Linux", "Darwin"] {
            let other_os = format!("uname() {{ echo {system}; }}");
            assert_eq!(found_after(home.path(), &other_os, &app, &[], true), None);
        }
        assert_eq!(
            found_after(
                home.path(),
                &format!("uname() {{ echo {WINDOWS_UNAME}; }}"),
                &app,
                &[],
                true
            ),
            Some(app.clone())
        );
        // One that is kept by the very path it is typed in is found before any
        // name is looked up.
        let stops = format!("uname() {{ echo {WINDOWS_UNAME}; }}; shopt() {{ exit 9; }}");
        let at_once = |path: &str| found_after(home.path(), &stops, path, &[&app], false);
        assert_eq!(at_once(&format!("{app}/")), Some(app.clone()));
        assert_eq!(at_once(&at("Src/Other")), None);
        // Also in a shell that takes a variable that is not set for an error.
        let strict = format!("uname() {{ echo {WINDOWS_UNAME}; }}; set -u");
        for alike in [&[][..], &[app.as_str()]] {
            assert_eq!(
                found_after(home.path(), &strict, &twice, alike, false),
                Some(at("Src/Other"))
            );
        }
        if !home.path().join("src").exists() {
            assert_eq!(find(&at("src/My [App]"), &[]), None);
            return;
        }
        assert_eq!(find(&at("SRC/my [aPP]/"), &[]), Some(app.clone()));
        assert_eq!(find(&at("src/ZOË"), &[]), Some(at("Src/Zoë")));
        // The server's and the share's names are not looked up.
        let names: Vec<&str> = share.splitn(5, '/').collect();
        let (server, inside) = (names[2..4].join("/"), names[4]);
        let shouted = |path: &str| format!("//{}/{inside}/{path}", server.to_uppercase());
        assert_eq!(find(&shouted("src/other"), &[]), Some(shouted("Src/Other")));

        // One that was added in other capitals keeps the path it has.
        let kept = shouted("src/MY [app]");
        for typed in [&app, &at("SRC/my [aPP]")] {
            assert_eq!(find(typed, &[&at("Src/Other"), &kept]), Some(kept.clone()));
        }
        assert_eq!(find(&app, &[&at("Src/Other")]), Some(app.clone()));
        // Also where the names may not be listed.
        let folder = home.path().join("Src");
        let allow = |mode| {
            std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        allow(0o311);
        let hidden = (find(&at("src/zoë"), &[]), find(&app, &[&kept]));
        allow(0o755);
        assert_eq!(hidden, (Some(at("Src/zoë")), Some(kept)));
    }

    #[test]
    fn folders_that_differ_in_capitals_are_kept_for_the_machine_to_tell_apart() {
        let mut folders = HostFolders::default();
        for path in ["C:/src/App", "C:/src/app/", "C:/src/app/sub", "C:/src/É", "C:/ΟΣ"] {
            folders.add("box", path).unwrap();
        }
        folders.add("other", "C:/src/APP").unwrap();
        assert_eq!(folders.of("box").count(), 5);
        assert_eq!(folders.alike("box", "C:/SRC/app"), ["C:/src/App", "C:/src/app"]);
        assert_eq!(folders.alike("box", "C:/src/app/"), ["C:/src/app", "C:/src/App"]);
        assert_eq!(folders.alike("box", "C:/src/é"), ["C:/src/É"]);
        assert_eq!(folders.alike("box", "C:/src//É/."), ["C:/src/É"]);
        for sigma in ["C:/Οσ", "C:/οσ"] {
            assert_eq!(folders.alike("box", sigma), ["C:/ΟΣ"]);
        }
        assert!(folders.alike("box", "C:/src").is_empty());
        folders.add("box", "//server/share/App").unwrap();
        folders.add("box", "/server/share/App").unwrap();
        folders.add("box", "/srv/App").unwrap();
        assert_eq!(folders.alike("box", "//SERVER/Share/app/"), ["//server/share/App"]);
        assert!(folders.alike("box", "//server/other/App").is_empty());
        assert!(folders.alike("box", "/srv/app").is_empty());
        assert!(folders.alike("box", "/srv/App").is_empty());
    }

    #[test]
    fn only_a_path_on_a_drive_or_a_share_is_replaced_by_what_a_machine_prints() {
        let found = found_folder("C:/users/me/", "Welcome\nC:/Users/Me/");
        assert_eq!(found, "C:/Users/Me");
        assert_eq!(found_folder("c:/", "\nC:/"), "C:/");
        for printed in ["", "Welcome", "C:/Users/Me/\nWelcome", "C:/Users/You/"] {
            assert_eq!(found_folder("C:/users/me/", printed), "C:/users/me");
        }
        assert_eq!(found_folder("//box/s/app/", "\n//box/s/App/"), "//box/s/App");
        for printed in ["", "Welcome", "/box/s/App/", "//", "C:/s/App/", "//box/s/old/"] {
            assert_eq!(found_folder("//box/s/app/", printed), "//box/s/app");
        }
        for printed in ["", "/home/me", "C:/Users/Me/", "//box/s/App/"] {
            assert_eq!(found_folder("/srv/app", printed), "/srv/app");
        }
    }

    #[test]
    fn host_folder_title_persists_and_survives_worktree_sync() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let mut folders = HostFolders::default();
        folders.add_repo(HostRepo {
            machine: "box".into(),
            path: "/srv/app".into(),
            name: "app".into(),
            local_repo: None,
            origin: None,
            managed: false,
        });
        let now = Instant::now();
        let listing = HostListing {
            worktrees: vec![
                ListedHostWorktree { path: "/srv/app".into(), branch: Some("main".into()) },
                ListedHostWorktree { path: "/srv/wt/feat".into(), branch: Some("feat".into()) },
            ],
            unsure: Vec::new(),
            moved: None,
            linked: Vec::new(),
            asked: now,
            answered: now,
        };
        folders.add_listed("box", "/srv/app", &listing);
        let wt_path = "ssh://box/srv/wt/feat";
        assert_eq!(folders.find(wt_path).unwrap().label(), "feat");
        assert!(folders.set_title(wt_path, "  \n\t  "));
        assert_eq!(folders.find(wt_path).unwrap().label(), "feat");
        let long = format!("  Billing\t\nrework  {}  ", "x".repeat(90));
        assert!(folders.set_title(wt_path, &long));
        let cleaned = folders.find(wt_path).unwrap().title.as_deref().unwrap();
        assert_eq!(cleaned.chars().count(), MAX_TITLE_CHARS);
        assert!(cleaned.starts_with("Billing rework "));
        assert!(folders.set_title(wt_path, "  Billing\t\nrework  "));
        assert_eq!(folders.find(wt_path).unwrap().label(), "Billing rework");
        folders.save(&paths).unwrap();

        let mut reloaded = HostFolders::load(&paths);
        assert_eq!(reloaded.find(wt_path).unwrap().label(), "Billing rework");

        // A later listing that updates the branch keeps the user's custom title.
        let later = Instant::now();
        let updated = HostListing {
            worktrees: vec![
                ListedHostWorktree { path: "/srv/app".into(), branch: Some("main".into()) },
                ListedHostWorktree {
                    path: "/srv/wt/feat".into(),
                    branch: Some("feat-renamed".into()),
                },
            ],
            unsure: Vec::new(),
            moved: None,
            linked: Vec::new(),
            asked: later,
            answered: later,
        };
        reloaded.sync_worktrees("box", "/srv/app", &updated, &[]);
        let kept = reloaded.find(wt_path).unwrap();
        assert_eq!(kept.branch.as_deref(), Some("feat-renamed"));
        assert_eq!(kept.label(), "Billing rework");
    }

    #[test]
    fn shown_reason_hides_address_and_header_secrets() {
        for (said, shown) in [
            (
                "proxy rejected Authorization: Bearer demo-token-12345",
                "proxy rejected Authorization: Bearer …",
            ),
            (
                "proxy rejected Authorization: Basic dXNlcjpwYXNz",
                "proxy rejected Authorization: Basic …",
            ),
            ("Proxy-Authorization: Basic dXNlcjpwYXNz failed", "Proxy-Authorization: Basic …"),
            ("Authorization=Basic dXNlcjpwYXNz failed", "Authorization=Basic … failed"),
            ("header X-Api-Key: secret-key-12345", "header X-Api-Key: …"),
            ("https://sam:demo-pass@proxy.test/api?token=abc", "https://…@proxy.test/api?…"),
            (
                "ssh: connect to host vps port 22: Connection refused",
                "ssh: connect to host vps port 22: Connection refused",
            ),
        ] {
            assert_eq!(shown_reason(said), shown, "{said}");
        }
    }
}
