//! Other machines, reached over ssh.
//!
//! herdr-core does the reaching: a machine is one of its `machine`s, added
//! by an ssh target, and a terminal there is `machine/t7`. What is here is
//! Tempest's side: how a folder on another machine is named wherever a
//! worktree path is used, which folders the user has added, the host
//! aliases of `~/.ssh/config` to offer, and the line that starts an agent
//! there.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::agents::{
    antigravity_args_override_settings, antigravity_remote_trust_settings, shell_quote,
};
use crate::config::{Paths, write_atomic};
use crate::file_tree::{self, DEFAULT_IGNORED_DIRS, DirEntry};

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

/// `ssh://<machine>/<absolute path there>`; none for a name or a path
/// that would not survive the round trip.
pub fn host_path(machine: &str, absolute: &str) -> Option<String> {
    (is_machine_name(machine) && absolute.starts_with('/'))
        .then(|| format!("{PREFIX}{machine}{absolute}"))
}

/// The machine and the path there; none for a local or malformed path.
pub fn parse_host_path(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix(PREFIX)?;
    let slash = rest.find('/')?;
    let (machine, absolute) = rest.split_at(slash);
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
/// `ssh://box/a` -> `ssh://box/`). `None` for the root `ssh://box/` or a
/// local path.
pub fn host_parent_dir(path: &str) -> Option<String> {
    let (machine, remote) = parse_host_path(path)?;
    let trimmed = remote.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let slash = trimmed.rfind('/')?;
    let parent = if slash == 0 { "/" } else { &trimmed[..slash] };
    host_path(machine, parent)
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

/// POSIX `/bin/sh` script (`$1` = file path, `$2` = expected `"<crc> <bytes>"`
/// or `""` when saving after acknowledging a conflict).
/// Exit codes:
/// - 0: safe to write
/// - 13: permission denied (read-only)
/// - 21: not a regular file
/// - 41: content checksum differs from expected (changed on disk)
/// - 44: file disappeared while expected to exist
/// - 45: target is a dangling symlink
pub const PRE_SAVE_CHECK_SCRIPT: &str = "\
if [ ! -e \"$1\" ]; then
  if [ -L \"$1\" ]; then exit 45; fi
  if [ -n \"$2\" ]; then exit 44; fi
  exit 0
fi
if [ ! -f \"$1\" ]; then exit 21; fi
if [ ! -w \"$1\" ]; then exit 13; fi
if [ -n \"$2\" ]; then
  actual=$(cksum < \"$1\" | awk '{print $1 \" \" $2}') || exit 1
  if [ \"$actual\" != \"$2\" ]; then exit 41; fi
fi";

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

/// A folder on another machine that the user works in: a worktree whose
/// terminals and agents run there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostFolder {
    /// herdr-core's name for the machine.
    pub machine: String,
    /// Absolute path there.
    pub path: String,
    /// What the sidebar calls it.
    pub name: String,
}

impl HostFolder {
    /// Its worktree path. Stored folders always have one.
    pub fn worktree_path(&self) -> String {
        host_path(&self.machine, &self.path).unwrap_or_default()
    }
}

/// The folders on other machines, kept in `hosts.json` beside the settings.
/// The machines themselves are herdr-core's to remember.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HostFolders {
    pub folders: Vec<HostFolder>,
    /// What tells this installation's terminals on a host from those of
    /// another Tempest that logs in to the same account: it names the
    /// herdr-core session used there. Made when the first host is added.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
}

fn file(paths: &Paths) -> PathBuf {
    paths.root().join("hosts.json")
}

impl HostFolders {
    /// Read the file. Missing or unreadable, there are none.
    pub fn load(paths: &Paths) -> HostFolders {
        let mut folders: HostFolders = std::fs::read(file(paths))
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default();
        folders.folders.retain(|folder| host_path(&folder.machine, &folder.path).is_some());
        folders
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

    /// Add a folder, named after its last part. Returns its worktree
    /// path; none if the machine's name or the path cannot be used. One
    /// already there is not added twice.
    pub fn add(&mut self, machine: &str, path: &str) -> Option<String> {
        let trimmed = if path.len() > 1 { path.trim_end_matches('/') } else { path };
        let worktree = host_path(machine, trimmed)?;
        if !self.folders.iter().any(|folder| folder.worktree_path() == worktree) {
            let name = trimmed.rsplit('/').find(|part| !part.is_empty()).unwrap_or("/").to_owned();
            self.folders.push(HostFolder {
                machine: machine.to_owned(),
                path: trimmed.to_owned(),
                name,
            });
        }
        Some(worktree)
    }

    pub fn remove(&mut self, worktree_path: &str) {
        self.folders.retain(|folder| folder.worktree_path() != worktree_path);
    }

    /// Forget a machine's folders, when the machine itself is forgotten.
    pub fn remove_machine(&mut self, machine: &str) {
        self.folders.retain(|folder| folder.machine != machine);
    }

    pub fn of<'a>(&'a self, machine: &'a str) -> impl Iterator<Item = &'a HostFolder> {
        self.folders.iter().filter(move |folder| folder.machine == machine)
    }

    pub fn find(&self, worktree_path: &str) -> Option<&HostFolder> {
        self.folders.iter().find(|folder| folder.worktree_path() == worktree_path)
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
    let command = std::iter::once(program)
        .chain(arguments.iter().map(String::as_str))
        .map(shell_quote)
        .collect::<Vec<_>>()
        .join(" ");
    let carried = shell_quote(&format!("unset TEMPEST_RUN; exec {command}"));
    format!(
        "TEMPEST_RUN={carried}; export TEMPEST_RUN; exec \"${{SHELL:-/bin/sh}}\" -l -c 'exec /bin/sh -c \"$TEMPEST_RUN\"'"
    )
}

/// The program and arguments that start an agent on another machine:
/// `kind` is claude, codex, pi or antigravity; `resume` picks up its last
/// conversation in that folder; `configured` are the arguments the
/// settings give that agent; `folder` is the working directory on that
/// machine (used by Antigravity to trust the folder for this session only,
/// without touching its config). Nothing of this machine's is passed: no
/// hooks, no MCP server and no keys, which are files and secrets here.
pub fn agent_command(
    kind: &str,
    resume: bool,
    configured: &[String],
    folder: Option<&str>,
) -> Option<Vec<String>> {
    let (program, resuming): (&str, &[&str]) = match kind {
        "claude" => ("claude", &["-c"]),
        "codex" => ("codex", &["resume", "--last"]),
        "pi" => ("pi", &["--continue"]),
        "antigravity" => ("agy", &["--continue"]),
        _ => return None,
    };
    let mut arguments: Vec<String> = Vec::new();
    // Codex takes its subcommand first.
    if resume && kind == "codex" {
        arguments.extend(resuming.iter().map(|word| (*word).to_owned()));
    }
    if kind == "antigravity"
        && !antigravity_args_override_settings(configured)
        && let Some(settings) = folder.and_then(antigravity_remote_trust_settings)
    {
        arguments.extend(["--settings".to_owned(), settings]);
    }
    arguments.extend(configured.iter().cloned());
    if resume && kind != "codex" {
        arguments.extend(resuming.iter().map(|word| (*word).to_owned()));
    }
    Some(vec!["/bin/sh".to_owned(), "-c".to_owned(), login_line(program, &arguments)])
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
            login_line("claude", &["--model".into(), "opus".into(), "-c".into()])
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
                    "--settings".into(),
                    r#"{"trustedWorkspaces":["/home/me/app"]}"#.into(),
                    "--continue".into(),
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
        assert_eq!(run(CREATE_FILE_SCRIPT, &[&root_str, "escape/pwn.txt"]).status.code(), Some(18));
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
}
