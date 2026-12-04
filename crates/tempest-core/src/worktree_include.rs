//! Copying gitignored files matched by `.worktreeinclude` into a newly created
//! worktree (or Jujutsu workspace).
//!
//! Matches the convention shared by Claude Code, Codex, and Orca:
//! `.worktreeinclude` sits at the root of the repository's main checkout and
//! uses `.gitignore`-style patterns (`#` comments, globs, directory patterns,
//! `!` negations). Only files that are **both** matched by `.worktreeinclude`
//! and ignored/untracked in both the source checkout and the destination
//! worktree are copied.
//!
//! Safety invariants enforced on every copy:
//! - Refuse patterns containing `..` segments or absolute paths (leading `/`
//!   or `\` or drive prefixes) and record them as skipped.
//! - Anchor directory traversal, source opens, destination creation, `fchmod`,
//!   and error-path `unlinkat` to validated directory file descriptors on Unix
//!   so concurrent symlink swaps cannot escape either worktree.
//! - Do not follow directory symlinks; for file symlinks, resolve component by
//!   component inside the source root and require the resolved target to be a
//!   regular, ignored, untracked file outside `.git`/`.jj`.
//! - Require the destination path to also be ignored and untracked under the
//!   destination worktree's revision so a branch that removed an ignore rule
//!   never receives a stageable secret.
//! - Create destination files with mode `0600` (`O_CREAT | O_EXCL | O_NOFOLLOW`)
//!   before copying bytes, apply the source's `mode & 0o777` via `fchmod` after
//!   writing, and clean up via `unlinkat` if writing or `fchmod` fails.
//! - Skip `.git` and `.jj` metadata unconditionally, and prune the destination
//!   worktree if it is nested inside an ignored directory of the source.
//! - Enforce file count and total byte caps so accidental patterns like
//!   `node_modules/` stop promptly with a clear message.
//! - Never fail worktree creation: copy errors are reported as skipped items.

use std::collections::{HashSet, VecDeque};
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Component, Path, PathBuf};

use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use serde::{Deserialize, Serialize};

use crate::types::VcsType;
use crate::vcs::Tool;

/// Name of the include file at the repository root.
pub const WORKTREE_INCLUDE_FILE: &str = ".worktreeinclude";

/// Default maximum number of files copied from `.worktreeinclude`.
pub const DEFAULT_MAX_FILES: usize = 500;

/// Default maximum total bytes copied from `.worktreeinclude` (50 MiB).
pub const DEFAULT_MAX_BYTES: u64 = 50 * 1024 * 1024;

/// Maximum size of `.worktreeinclude` itself (1 MiB).
const MAX_INCLUDE_FILE_BYTES: u64 = 1024 * 1024;

/// Maximum symlink hops resolved inside the source checkout.
const MAX_SYMLINK_HOPS: usize = 16;

/// Bounds on how much `.worktreeinclude` may copy into one worktree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CopyLimits {
    pub max_files: usize,
    pub max_bytes: u64,
}

impl Default for CopyLimits {
    fn default() -> Self {
        Self { max_files: DEFAULT_MAX_FILES, max_bytes: DEFAULT_MAX_BYTES }
    }
}

/// One pattern or file that `.worktreeinclude` did not copy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkippedEntry {
    pub path: String,
    pub reason: String,
}

/// What `.worktreeinclude` copied and skipped during worktree creation.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeIncludeReport {
    pub copied: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<SkippedEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_reached: Option<String>,
}

impl WorktreeIncludeReport {
    /// True when nothing was copied, nothing was skipped, and no limit was hit.
    pub fn is_empty(&self) -> bool {
        self.copied.is_empty() && self.skipped.is_empty() && self.limit_reached.is_none()
    }

    /// A concise human-readable summary suitable for notices and CLI output.
    /// Returns `None` when there is nothing to report.
    pub fn summary(&self) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let mut parts: Vec<String> = Vec::new();
        if !self.copied.is_empty() {
            let n = self.copied.len();
            let noun = if n == 1 { "file" } else { "files" };
            parts.push(format!("Copied {n} {noun} from {WORKTREE_INCLUDE_FILE}"));
        }
        if !self.skipped.is_empty() {
            let n = self.skipped.len();
            let shown: Vec<String> = self
                .skipped
                .iter()
                .take(3)
                .map(|entry| format!("{}: {}", entry.path, entry.reason))
                .collect();
            let mut detail = shown.join(", ");
            if n > 3 {
                detail.push_str(&format!(", +{} more", n - 3));
            }
            if parts.is_empty() {
                parts.push(format!("{WORKTREE_INCLUDE_FILE}: skipped {n} ({detail})"));
            } else {
                parts.push(format!("skipped {n} ({detail})"));
            }
        }
        if let Some(limit) = &self.limit_reached {
            if parts.is_empty() {
                parts.push(format!("{WORKTREE_INCLUDE_FILE}: stopped ({limit})"));
            } else {
                parts.push(format!("stopped ({limit})"));
            }
        }
        Some(parts.join("; "))
    }
}

/// Format a byte count for human messages (e.g. `50 MiB`, `12 KiB`, `512 B`).
fn format_bytes(bytes: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    const KIB: u64 = 1024;
    if bytes >= MIB && bytes.is_multiple_of(MIB) {
        format!("{} MiB", bytes / MIB)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB && bytes.is_multiple_of(KIB) {
        format!("{} KiB", bytes / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Unescape gitignore backslash escapes for safety inspection.
fn unescape_gitignore(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            } else {
                out.push('\\');
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Trim unescaped trailing spaces/tabs per gitignore rules.
fn trim_unescaped_trailing_space(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut end = bytes.len();
    while end > 0 && matches!(bytes[end - 1], b' ' | b'\t') {
        let mut backslashes = 0usize;
        let mut cursor = end - 1;
        while cursor > 0 && bytes[cursor - 1] == b'\\' {
            backslashes += 1;
            cursor -= 1;
        }
        if backslashes % 2 == 1 {
            break;
        }
        end -= 1;
    }
    &line[..end]
}

/// Validate one non-comment pattern line from `.worktreeinclude`.
/// Returns `Err(reason)` if the pattern must be refused for safety.
fn validate_pattern(raw_line: &str) -> Result<(), &'static str> {
    if raw_line.contains('\0') {
        return Err("contains NUL byte");
    }
    let trimmed = trim_unescaped_trailing_space(raw_line);
    // Strip a leading unescaped `!` (negation) before validating the path part.
    let inner = trimmed.strip_prefix('!').unwrap_or(trimmed);
    if inner.is_empty() {
        return Err("empty pattern");
    }
    let unescaped = unescape_gitignore(inner);
    let is_windows_drive = |text: &str| {
        let b = text.as_bytes();
        b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
    };
    if inner.starts_with('/')
        || inner.starts_with('\\')
        || unescaped.starts_with('/')
        || unescaped.starts_with('\\')
        || Path::new(inner).is_absolute()
        || Path::new(&unescaped).is_absolute()
        || is_windows_drive(inner)
        || is_windows_drive(&unescaped)
    {
        return Err("absolute pattern refused");
    }
    let has_parent_segment = |text: &str| text.split(['/', '\\']).any(|segment| segment == "..");
    if has_parent_segment(inner) || has_parent_segment(&unescaped) {
        return Err("'..' pattern refused");
    }
    let is_vcs_metadata =
        |text: &str| matches!(text.split(['/', '\\']).next().unwrap_or(""), ".git" | ".jj");
    if is_vcs_metadata(inner) || is_vcs_metadata(&unescaped) {
        return Err("VCS metadata is never copied");
    }
    Ok(())
}

/// One validated rule in `.worktreeinclude`, kept in file order so later rules
/// (including directory exclusions like `!private/` after `*.env`) override
/// earlier rules accurately.
struct IncludeRule {
    is_negation: bool,
    matcher: Gitignore,
}

impl IncludeRule {
    fn matches(&self, rel: &Path, is_dir: bool) -> bool {
        matches!(self.matcher.matched(rel, is_dir), Match::Ignore(_))
    }
}

/// Compiled `.worktreeinclude` rules.
struct IncludeMatcher {
    rules: Vec<IncludeRule>,
    has_positive_rules: bool,
    /// If true, at least one positive pattern can match inside arbitrary
    /// subdirectories (unanchored name, leading `**`, or glob in first segment).
    can_match_anywhere: bool,
    /// Known literal top-level directory prefixes of anchored positive patterns.
    anchored_prefixes: Vec<String>,
}

impl IncludeMatcher {
    fn parse(root: &Path, contents: &str, skipped: &mut Vec<SkippedEntry>) -> Self {
        let mut rules = Vec::new();
        let mut has_positive_rules = false;
        let mut can_match_anywhere = false;
        let mut anchored_prefixes = Vec::new();

        for raw in contents.lines() {
            let line = raw.strip_suffix('\r').unwrap_or(raw);
            if line.trim().is_empty() || line.starts_with('#') {
                continue;
            }
            if let Err(reason) = validate_pattern(line) {
                skipped.push(SkippedEntry {
                    path: trim_unescaped_trailing_space(line).to_owned(),
                    reason: reason.to_owned(),
                });
                continue;
            }
            let trimmed = trim_unescaped_trailing_space(line);
            let (is_negation, positive_pattern) = match trimmed.strip_prefix('!') {
                Some(rest) => {
                    // Escape leading `!` or `#` so the single-rule Gitignore
                    // evaluates it as a positive pattern; negation is handled
                    // explicitly by `is_negation`.
                    let escaped = if rest.starts_with(['!', '#']) {
                        format!("\\{rest}")
                    } else {
                        rest.to_owned()
                    };
                    (true, escaped)
                }
                None => (false, trimmed.to_owned()),
            };
            let mut builder = GitignoreBuilder::new(root);
            if let Err(error) = builder.add_line(None, &positive_pattern) {
                skipped.push(SkippedEntry {
                    path: trimmed.to_owned(),
                    reason: format!("invalid pattern ({error})"),
                });
                continue;
            }
            let matcher = match builder.build() {
                Ok(matcher) => matcher,
                Err(error) => {
                    skipped.push(SkippedEntry {
                        path: trimmed.to_owned(),
                        reason: format!("invalid pattern ({error})"),
                    });
                    continue;
                }
            };
            rules.push(IncludeRule { is_negation, matcher });
            if !is_negation {
                has_positive_rules = true;
                let normalized = trimmed.trim_end_matches('/');
                if let Some((first, _)) = normalized.split_once('/') {
                    let has_glob = first.contains(['*', '?', '[', '\\']);
                    if has_glob || first.is_empty() {
                        can_match_anywhere = true;
                    } else {
                        anchored_prefixes.push(first.to_owned());
                    }
                } else {
                    can_match_anywhere = true;
                }
            }
        }

        Self { rules, has_positive_rules, can_match_anywhere, anchored_prefixes }
    }

    /// Whether a file at `rel_path` (relative to the repository root) is
    /// included by `.worktreeinclude`.
    ///
    /// Evaluates rules in reverse file order (last matching rule wins), checking
    /// both the file itself and every ancestor directory against each rule so:
    /// - `config/local/` followed by `!config/local/prod.json` excludes `prod.json`,
    /// - `*.env` followed by `!private/` excludes `private/credentials.env`, and
    /// - a later positive rule `private/ok.env` re-includes `private/ok.env`.
    fn is_file_included(&self, rel_path: &Path) -> bool {
        for rule in self.rules.iter().rev() {
            let matched = rule.matches(rel_path, false)
                || rel_path
                    .ancestors()
                    .skip(1)
                    .filter(|ancestor| !ancestor.as_os_str().is_empty())
                    .any(|ancestor| rule.matches(ancestor, true));
            if matched {
                return !rule.is_negation;
            }
        }
        false
    }

    /// Whether any file inside `rel_dir` could possibly match a positive rule.
    fn could_match_inside(&self, rel_dir: &Path) -> bool {
        if !self.has_positive_rules {
            return false;
        }
        // If a negation rule matches this directory (or an ancestor) and no
        // later positive rule follows it, nothing inside can be included.
        for (idx, rule) in self.rules.iter().enumerate().rev() {
            let dir_matched = rel_dir
                .ancestors()
                .filter(|ancestor| !ancestor.as_os_str().is_empty())
                .any(|ancestor| rule.matches(ancestor, true));
            if dir_matched {
                if !rule.is_negation {
                    return true;
                }
                let any_later_positive = self.rules[idx + 1..].iter().any(|r| !r.is_negation);
                if !any_later_positive {
                    return false;
                }
                break;
            }
        }
        if self.can_match_anywhere {
            return true;
        }
        let Some(first) = rel_dir.components().next().and_then(|c| match c {
            Component::Normal(s) => s.to_str(),
            _ => None,
        }) else {
            return false;
        };
        self.anchored_prefixes.iter().any(|prefix| prefix == first)
    }
}

/// True if `rel` is a purely relative normal path that never touches `.git` or `.jj`.
fn is_safe_relative_path(rel: &Path) -> bool {
    let mut components = rel.components();
    let Some(first) = components.next() else {
        return false;
    };
    let Component::Normal(first_name) = first else {
        return false;
    };
    if first_name == ".git" || first_name == ".jj" {
        return false;
    }
    for comp in components {
        match comp {
            Component::Normal(name) if name != ".git" && name != ".jj" => {}
            _ => return false,
        }
    }
    true
}

// --- FD-anchored filesystem primitives (Unix) ---

fn cstring_os(s: &OsStr) -> Result<CString, String> {
    CString::new(s.as_bytes()).map_err(|_| "path contains NUL byte".to_owned())
}

fn open_dir_fd(path: &Path) -> io::Result<OwnedFd> {
    let cpath = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
    let fd =
        unsafe { libc::open(cpath.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn openat_dir_nofollow(parent_fd: RawFd, name: &OsStr) -> io::Result<OwnedFd> {
    let cname = CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in filename"))?;
    let fd = unsafe {
        libc::openat(
            parent_fd,
            cname.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn openat_file_nofollow(parent_fd: RawFd, name: &OsStr) -> io::Result<OwnedFd> {
    let cname = CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in filename"))?;
    let fd = unsafe {
        libc::openat(
            parent_fd,
            cname.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn is_symlink_at(parent_fd: RawFd, name: &OsStr) -> bool {
    let Ok(cname) = cstring_os(name) else {
        return false;
    };
    let mut stat_buf: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::fstatat(parent_fd, cname.as_ptr(), &mut stat_buf, libc::AT_SYMLINK_NOFOLLOW)
    };
    rc == 0 && (stat_buf.st_mode & libc::S_IFMT) == libc::S_IFLNK
}

fn readlinkat_os(parent_fd: RawFd, name: &OsStr) -> io::Result<OsString> {
    let cname = CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in filename"))?;
    let mut cap = 256usize;
    loop {
        let mut buf = vec![0u8; cap];
        let n = unsafe {
            libc::readlinkat(
                parent_fd,
                cname.as_ptr(),
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let n = n as usize;
        if n < buf.len() {
            buf.truncate(n);
            return Ok(OsStr::from_bytes(&buf).to_os_string());
        }
        cap = cap.saturating_mul(2).min(64 * 1024);
        if n >= 64 * 1024 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "symlink target too long"));
        }
    }
}

/// Resolve `rel` strictly inside `src_root_fd` component by component using
/// `openat(..., O_NOFOLLOW)` and `readlinkat`. Never escapes `src_root_fd`,
/// never enters `.git` or `.jj`, and returns the opened [`File`], its resolved
/// relative path inside `src_canon`, its `fstat` metadata, and whether any
/// symlink was traversed.
fn open_contained_source_file(
    src_root_fd: RawFd,
    src_canon: &Path,
    rel: &Path,
) -> Result<(File, PathBuf, fs::Metadata, bool), String> {
    let mut queue: VecDeque<OsString> = VecDeque::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(s) => queue.push_back(s.to_os_string()),
            _ => return Err("unsafe path".to_owned()),
        }
    }
    if queue.is_empty() {
        return Err("empty path".to_owned());
    }

    let mut dir_stack: Vec<(OsString, OwnedFd)> = Vec::new();
    let mut symlink_hops = 0usize;
    let mut followed_symlink = false;

    while let Some(comp) = queue.pop_front() {
        if comp == "." {
            continue;
        }
        if comp == ".." {
            if dir_stack.pop().is_none() {
                return Err("symlink points outside repository".to_owned());
            }
            continue;
        }
        if comp == ".git" || comp == ".jj" {
            return Err(if followed_symlink {
                "symlink points into VCS metadata".to_owned()
            } else {
                "VCS metadata is never copied".to_owned()
            });
        }

        let cur_fd = dir_stack.last().map_or(src_root_fd, |(_, fd)| fd.as_raw_fd());
        let is_leaf = queue.is_empty();

        if !is_leaf {
            match openat_dir_nofollow(cur_fd, &comp) {
                Ok(child_fd) => dir_stack.push((comp, child_fd)),
                Err(err)
                    if err.raw_os_error() == Some(libc::ELOOP)
                        || (err.raw_os_error() == Some(libc::ENOTDIR)
                            && is_symlink_at(cur_fd, &comp)) =>
                {
                    expand_symlink(
                        cur_fd,
                        &comp,
                        src_canon,
                        &mut dir_stack,
                        &mut queue,
                        &mut symlink_hops,
                        &mut followed_symlink,
                    )?;
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound && followed_symlink => {
                    return Err("broken symlink".to_owned());
                }
                Err(err) => return Err(err.to_string()),
            }
        } else {
            match openat_file_nofollow(cur_fd, &comp) {
                Ok(file_fd) => {
                    let file = File::from(file_fd);
                    let meta = file.metadata().map_err(|e| e.to_string())?;
                    if !meta.is_file() {
                        return Err(if followed_symlink {
                            "symlink does not point to a regular file".to_owned()
                        } else {
                            "not a regular file".to_owned()
                        });
                    }
                    let mut resolved_rel = PathBuf::new();
                    for (part, _) in &dir_stack {
                        resolved_rel.push(part);
                    }
                    resolved_rel.push(&comp);
                    return Ok((file, resolved_rel, meta, followed_symlink));
                }
                Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
                    expand_symlink(
                        cur_fd,
                        &comp,
                        src_canon,
                        &mut dir_stack,
                        &mut queue,
                        &mut symlink_hops,
                        &mut followed_symlink,
                    )?;
                }
                Err(err) if err.raw_os_error() == Some(libc::EISDIR) => {
                    return Err(if followed_symlink {
                        "symlink does not point to a regular file".to_owned()
                    } else {
                        "not a regular file".to_owned()
                    });
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound && followed_symlink => {
                    return Err("broken symlink".to_owned());
                }
                Err(err) => return Err(err.to_string()),
            }
        }
    }

    Err(if followed_symlink {
        "symlink does not point to a regular file".to_owned()
    } else {
        "not a regular file".to_owned()
    })
}

fn expand_symlink(
    cur_fd: RawFd,
    comp: &OsStr,
    src_canon: &Path,
    dir_stack: &mut Vec<(OsString, OwnedFd)>,
    queue: &mut VecDeque<OsString>,
    symlink_hops: &mut usize,
    followed_symlink: &mut bool,
) -> Result<(), String> {
    *followed_symlink = true;
    *symlink_hops += 1;
    if *symlink_hops > MAX_SYMLINK_HOPS {
        return Err("too many symlink hops".to_owned());
    }
    let raw_target = readlinkat_os(cur_fd, comp).map_err(|e| e.to_string())?;
    let target_path = Path::new(&raw_target);
    let mut new_parts: Vec<OsString> = Vec::new();
    if target_path.is_absolute() {
        let Ok(inside) = target_path.strip_prefix(src_canon) else {
            return Err("symlink points outside repository".to_owned());
        };
        dir_stack.clear();
        for c in inside.components() {
            match c {
                Component::Normal(s) => new_parts.push(s.to_os_string()),
                Component::ParentDir => new_parts.push(OsString::from("..")),
                Component::CurDir => {}
                _ => return Err("symlink points outside repository".to_owned()),
            }
        }
    } else {
        for c in target_path.components() {
            match c {
                Component::Normal(s) => new_parts.push(s.to_os_string()),
                Component::ParentDir => new_parts.push(OsString::from("..")),
                Component::CurDir => {}
                _ => return Err("symlink points outside repository".to_owned()),
            }
        }
    }
    if new_parts.is_empty() {
        return Err("symlink does not point to a regular file".to_owned());
    }
    for part in new_parts.into_iter().rev() {
        queue.push_front(part);
    }
    Ok(())
}

/// Walk and create parent directory components strictly inside `dst_root_fd`
/// using `mkdirat` and `openat(..., O_DIRECTORY | O_NOFOLLOW)`. Returns an
/// [`OwnedFd`] to the validated leaf parent directory.
fn open_or_create_dest_parent(dst_root_fd: RawFd, rel_parent: &Path) -> Result<OwnedFd, String> {
    let mut current: Option<OwnedFd> = None;
    for component in rel_parent.components() {
        let Component::Normal(name) = component else {
            return Err("unsafe destination path".to_owned());
        };
        if name == ".git" || name == ".jj" {
            return Err("VCS metadata is never copied".to_owned());
        }
        let parent_fd = current.as_ref().map_or(dst_root_fd, AsRawFd::as_raw_fd);
        let cname = cstring_os(name)?;
        let rc = unsafe { libc::mkdirat(parent_fd, cname.as_ptr(), 0o755) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::AlreadyExists {
                return Err(err.to_string());
            }
        }
        match openat_dir_nofollow(parent_fd, name) {
            Ok(next_fd) => current = Some(next_fd),
            Err(err)
                if err.raw_os_error() == Some(libc::ELOOP)
                    || (err.raw_os_error() == Some(libc::ENOTDIR)
                        && is_symlink_at(parent_fd, name)) =>
            {
                return Err("destination parent is a symlink".to_owned());
            }
            Err(err) if err.raw_os_error() == Some(libc::ENOTDIR) => {
                return Err("destination parent is not a directory".to_owned());
            }
            Err(err) => return Err(err.to_string()),
        }
    }
    match current {
        Some(fd) => Ok(fd),
        None => {
            let dup = unsafe { libc::fcntl(dst_root_fd, libc::F_DUPFD_CLOEXEC, 0) };
            if dup < 0 {
                Err(io::Error::last_os_error().to_string())
            } else {
                Ok(unsafe { OwnedFd::from_raw_fd(dup) })
            }
        }
    }
}

/// Create a new file strictly inside `parent_fd` with restrictive initial mode
/// `0600`, `O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC`.
fn create_dest_file_at(parent_fd: RawFd, leaf: &CString) -> io::Result<File> {
    let fd = unsafe {
        libc::openat(
            parent_fd,
            leaf.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn unlink_at(parent_fd: RawFd, leaf: &CString) {
    unsafe {
        libc::unlinkat(parent_fd, leaf.as_ptr(), 0);
    }
}

fn fchmod_file(file: &File, mode: u32) -> io::Result<()> {
    let rc = unsafe { libc::fchmod(file.as_raw_fd(), (mode & 0o777) as libc::mode_t) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Copy files matched by `.worktreeinclude` from `source_root` (the main
/// checkout) into `dest_root` (the newly created worktree).
///
/// Returns `None` when `.worktreeinclude` does not exist or has nothing to
/// report (for example, only comments and no matched files). Never returns an
/// error that would fail worktree creation; any problems are captured in the
/// returned [`WorktreeIncludeReport`].
pub fn copy_worktree_includes(
    source_root: &Path,
    dest_root: &Path,
    vcs_type: VcsType,
    vcs_tool: &Tool,
    limits: CopyLimits,
) -> Option<WorktreeIncludeReport> {
    let (src_canon, dst_canon) = match (fs::canonicalize(source_root), fs::canonicalize(dest_root))
    {
        (Ok(src), Ok(dst)) => (src, dst),
        (Err(error), _) | (_, Err(error)) => {
            // Only report if `.worktreeinclude` might exist.
            if !source_root.join(WORKTREE_INCLUDE_FILE).exists() {
                return None;
            }
            return Some(WorktreeIncludeReport {
                copied: Vec::new(),
                skipped: vec![SkippedEntry {
                    path: WORKTREE_INCLUDE_FILE.to_owned(),
                    reason: format!("could not resolve worktree path: {error}"),
                }],
                limit_reached: None,
            });
        }
    };

    if src_canon == dst_canon {
        return None;
    }

    let (src_root_fd, dst_root_fd) = match (open_dir_fd(&src_canon), open_dir_fd(&dst_canon)) {
        (Ok(src_fd), Ok(dst_fd)) => (src_fd, dst_fd),
        (Err(error), _) | (_, Err(error)) => {
            return Some(WorktreeIncludeReport {
                copied: Vec::new(),
                skipped: vec![SkippedEntry {
                    path: WORKTREE_INCLUDE_FILE.to_owned(),
                    reason: format!("could not open worktree directory: {error}"),
                }],
                limit_reached: None,
            });
        }
    };

    let mut report = WorktreeIncludeReport::default();

    // Open `.worktreeinclude` anchored to `src_root_fd` (no pathname TOCTOU).
    let contents = match read_safe_include_file(src_root_fd.as_raw_fd(), &src_canon) {
        Ok(Some(contents)) => contents,
        Ok(None) => return None,
        Err(reason) => {
            report.skipped.push(SkippedEntry { path: WORKTREE_INCLUDE_FILE.to_owned(), reason });
            return Some(report);
        }
    };

    let matcher = IncludeMatcher::parse(&src_canon, &contents, &mut report.skipped);
    if !matcher.has_positive_rules {
        return (!report.is_empty()).then_some(report);
    }

    // If the new worktree sits inside an ignored directory of the source
    // checkout (e.g. `.claude/worktrees/…`), prune it from source discovery so
    // it can never be copied into itself.
    let dst_rel_in_src = dst_canon.strip_prefix(&src_canon).ok().map(Path::to_path_buf);

    let mut copier = Copier {
        src_canon: &src_canon,
        dst_canon: &dst_canon,
        src_root_fd: src_root_fd.as_raw_fd(),
        dst_root_fd: dst_root_fd.as_raw_fd(),
        dst_rel_in_src: dst_rel_in_src.as_deref(),
        matcher: &matcher,
        limits,
        copied_bytes: 0,
        report: &mut report,
    };

    match vcs_type {
        VcsType::Git => copier.run_git(vcs_tool),
        VcsType::Jj => copier.run_jj(vcs_tool),
    }

    (!report.is_empty()).then_some(report)
}

/// Read `.worktreeinclude` anchored to `src_root_fd`. Returns `Ok(None)` when
/// the file does not exist; `Err(reason)` if it escapes the repo, targets VCS
/// metadata, is not a regular file, or exceeds the size cap.
fn read_safe_include_file(src_root_fd: RawFd, src_canon: &Path) -> Result<Option<String>, String> {
    // Distinguish absent `.worktreeinclude` from broken symlinks via `fstatat`
    // with `AT_SYMLINK_NOFOLLOW`.
    let name = CString::new(WORKTREE_INCLUDE_FILE).expect("static filename");
    let mut stat_buf: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::fstatat(src_root_fd, name.as_ptr(), &mut stat_buf, libc::AT_SYMLINK_NOFOLLOW)
    };
    if rc < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(format!("could not inspect {WORKTREE_INCLUDE_FILE}: {err}"));
    }

    let (file, _resolved_rel, _meta, _was_symlink) =
        open_contained_source_file(src_root_fd, src_canon, Path::new(WORKTREE_INCLUDE_FILE))?;
    let mut buf = Vec::new();
    file.take(MAX_INCLUDE_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|error| format!("could not read {WORKTREE_INCLUDE_FILE}: {error}"))?;
    if buf.len() as u64 > MAX_INCLUDE_FILE_BYTES {
        return Err(format!("exceeds {} size limit", format_bytes(MAX_INCLUDE_FILE_BYTES)));
    }
    String::from_utf8(buf).map(Some).map_err(|_| "file is not valid UTF-8".to_owned())
}

enum IgnoreAuthority<'a> {
    Git {
        git: &'a Tool,
    },
    Jj {
        src_tracked: HashSet<PathBuf>,
        dst_tracked: HashSet<PathBuf>,
        src_base: Vec<Gitignore>,
        dst_base: Vec<Gitignore>,
    },
}

impl IgnoreAuthority<'_> {
    /// True if `rel` is ignored and untracked in `root` (source or dest).
    fn is_ignored_in(&self, root: &Path, is_dest: bool, rel: &Path) -> Result<bool, String> {
        match self {
            IgnoreAuthority::Git { git } => git_is_path_ignored(git, root, rel),
            IgnoreAuthority::Jj { src_tracked, dst_tracked, src_base, dst_base } => {
                let tracked = if is_dest { dst_tracked } else { src_tracked };
                if tracked.contains(rel) {
                    return Ok(false);
                }
                let base = if is_dest { dst_base } else { src_base };
                Ok(is_gitignored_in_tree(root, base, rel))
            }
        }
    }
}

struct Copier<'a> {
    src_canon: &'a Path,
    dst_canon: &'a Path,
    src_root_fd: RawFd,
    dst_root_fd: RawFd,
    dst_rel_in_src: Option<&'a Path>,
    matcher: &'a IncludeMatcher,
    limits: CopyLimits,
    copied_bytes: u64,
    report: &'a mut WorktreeIncludeReport,
}

impl Copier<'_> {
    fn stopped(&self) -> bool {
        self.report.limit_reached.is_some()
    }

    fn is_inside_dest(&self, rel: &Path) -> bool {
        self.dst_rel_in_src.is_some_and(|dst_rel| rel == dst_rel || rel.starts_with(dst_rel))
    }

    /// Discover ignored untracked entries in a Git repository via
    /// `git ls-files --others --ignored --exclude-standard --directory -z`,
    /// then match against `.worktreeinclude` and copy.
    fn run_git(&mut self, git: &Tool) {
        let args = ["ls-files", "--others", "--ignored", "--exclude-standard", "--directory", "-z"];
        let (code, stdout, stderr) = match git.output_raw(&args, self.src_canon) {
            Ok(result) => result,
            Err(error) => {
                self.report.skipped.push(SkippedEntry {
                    path: WORKTREE_INCLUDE_FILE.to_owned(),
                    reason: format!("could not list ignored files: {error}"),
                });
                return;
            }
        };
        if code != 0 {
            let detail = stderr.trim();
            self.report.skipped.push(SkippedEntry {
                path: WORKTREE_INCLUDE_FILE.to_owned(),
                reason: if detail.is_empty() {
                    format!("git ls-files failed (exit {code})")
                } else {
                    format!("git ls-files failed: {detail}")
                },
            });
            return;
        }

        let mut entries: Vec<(PathBuf, bool)> = Vec::new();
        for raw in stdout.split(|byte| *byte == 0) {
            if raw.is_empty() {
                continue;
            }
            let Ok(text) = std::str::from_utf8(raw) else {
                continue;
            };
            let is_dir = text.ends_with('/');
            let trimmed = text.trim_end_matches('/');
            if trimmed.is_empty() {
                continue;
            }
            entries.push((PathBuf::from(trimmed), is_dir));
        }
        entries.sort();
        entries.dedup();

        let authority = IgnoreAuthority::Git { git };
        let mut covered_dirs: HashSet<PathBuf> = HashSet::new();
        for (rel, is_dir) in entries {
            if self.stopped() {
                break;
            }
            if !is_safe_relative_path(&rel) || self.is_inside_dest(&rel) {
                continue;
            }
            if rel.ancestors().skip(1).any(|ancestor| covered_dirs.contains(ancestor)) {
                continue;
            }
            if is_dir {
                covered_dirs.insert(rel.clone());
                if self.matcher.could_match_inside(&rel) {
                    self.walk_ignored_dir(&rel, &authority);
                }
            } else if self.matcher.is_file_included(&rel) {
                self.copy_candidate(&rel, &authority);
            }
        }
    }

    /// Discover ignored untracked files in a Jujutsu repository (colocated or
    /// non-colocated) by reading tracked files from `jj file list` (failing
    /// closed on error) and walking with `.gitignore` rules.
    fn run_jj(&mut self, jj: &Tool) {
        let src_tracked = match jj_tracked_files(jj, self.src_canon) {
            Ok(tracked) => tracked,
            Err(error) => {
                self.report.skipped.push(SkippedEntry {
                    path: WORKTREE_INCLUDE_FILE.to_owned(),
                    reason: format!("could not list tracked jj files in source: {error}"),
                });
                return;
            }
        };
        let dst_tracked = match jj_tracked_files(jj, self.dst_canon) {
            Ok(tracked) => tracked,
            Err(error) => {
                self.report.skipped.push(SkippedEntry {
                    path: WORKTREE_INCLUDE_FILE.to_owned(),
                    reason: format!("could not list tracked jj files in destination: {error}"),
                });
                return;
            }
        };
        let tracked_dirs: HashSet<PathBuf> = src_tracked
            .iter()
            .flat_map(|path| path.ancestors().skip(1).map(Path::to_path_buf))
            .filter(|dir| !dir.as_os_str().is_empty())
            .collect();

        let src_base = base_gitignores(self.src_canon);
        let dst_base = base_gitignores(self.dst_canon);
        let mut ignore_stack = src_base.clone();
        let authority = IgnoreAuthority::Jj { src_tracked, dst_tracked, src_base, dst_base };

        self.walk_jj_dir(Path::new(""), &tracked_dirs, &mut ignore_stack, &authority);
    }

    fn walk_jj_dir(
        &mut self,
        rel_dir: &Path,
        tracked_dirs: &HashSet<PathBuf>,
        ignore_stack: &mut Vec<Gitignore>,
        authority: &IgnoreAuthority,
    ) {
        if self.stopped() {
            return;
        }
        let abs_dir = if rel_dir.as_os_str().is_empty() {
            self.src_canon.to_path_buf()
        } else {
            self.src_canon.join(rel_dir)
        };

        // Load `.gitignore` in this directory if it is a safe regular file.
        let mut pushed_ignore = false;
        let gi_path = abs_dir.join(".gitignore");
        if let Ok(meta) = fs::symlink_metadata(&gi_path)
            && meta.file_type().is_file()
        {
            let mut builder = GitignoreBuilder::new(&abs_dir);
            let _ = builder.add(&gi_path);
            if let Ok(gi) = builder.build()
                && !gi.is_empty()
            {
                ignore_stack.push(gi);
                pushed_ignore = true;
            }
        }

        let entries = match sorted_dir_entries(&abs_dir) {
            Ok(entries) => entries,
            Err(_) => {
                if pushed_ignore {
                    ignore_stack.pop();
                }
                return;
            }
        };

        let src_tracked = match authority {
            IgnoreAuthority::Jj { src_tracked, .. } => src_tracked,
            IgnoreAuthority::Git { .. } => unreachable!(),
        };

        for (name, file_type) in entries {
            if self.stopped() {
                break;
            }
            if name == ".git" || name == ".jj" {
                continue;
            }
            let rel = if rel_dir.as_os_str().is_empty() {
                PathBuf::from(&name)
            } else {
                rel_dir.join(&name)
            };
            if !is_safe_relative_path(&rel) || self.is_inside_dest(&rel) {
                continue;
            }
            let abs = self.src_canon.join(&rel);
            let is_dir = file_type.is_dir();
            let ignored = is_gitignored(ignore_stack, &abs, is_dir);

            if is_dir {
                if ignored && !tracked_dirs.contains(&rel) {
                    if self.matcher.could_match_inside(&rel) {
                        self.walk_ignored_dir(&rel, authority);
                    }
                } else {
                    self.walk_jj_dir(&rel, tracked_dirs, ignore_stack, authority);
                }
            } else if ignored && !src_tracked.contains(&rel) && self.matcher.is_file_included(&rel)
            {
                self.copy_candidate(&rel, authority);
            }
        }

        if pushed_ignore {
            ignore_stack.pop();
        }
    }

    /// Recursively walk a directory known to be entirely ignored and untracked,
    /// without following symlinks and skipping `.git` / `.jj` and any nested
    /// destination worktree.
    fn walk_ignored_dir(&mut self, root_rel: &Path, authority: &IgnoreAuthority) {
        let mut stack: Vec<PathBuf> = vec![root_rel.to_path_buf()];
        while let Some(rel_dir) = stack.pop() {
            if self.stopped() {
                break;
            }
            if self.is_inside_dest(&rel_dir) {
                continue;
            }
            let abs_dir = self.src_canon.join(&rel_dir);
            let Ok(dir_meta) = fs::symlink_metadata(&abs_dir) else {
                continue;
            };
            if !dir_meta.file_type().is_dir() {
                continue;
            }
            let Ok(entries) = sorted_dir_entries(&abs_dir) else {
                continue;
            };
            let mut subdirs = Vec::new();
            for (name, file_type) in entries {
                if self.stopped() {
                    break;
                }
                if name == ".git" || name == ".jj" {
                    continue;
                }
                let rel = rel_dir.join(&name);
                if !is_safe_relative_path(&rel) || self.is_inside_dest(&rel) {
                    continue;
                }
                if file_type.is_dir() {
                    if self.matcher.could_match_inside(&rel) {
                        subdirs.push(rel);
                    }
                } else if self.matcher.is_file_included(&rel) {
                    self.copy_candidate(&rel, authority);
                }
            }
            for sub in subdirs.into_iter().rev() {
                stack.push(sub);
            }
        }
    }

    /// Validate and copy one matched, ignored candidate file from `src_root_fd`
    /// into `dst_root_fd`, anchored to directory file descriptors throughout.
    fn copy_candidate(&mut self, rel: &Path, authority: &IgnoreAuthority) {
        let rel_display = rel.to_string_lossy().into_owned();
        if !is_safe_relative_path(rel) || self.is_inside_dest(rel) {
            self.report
                .skipped
                .push(SkippedEntry { path: rel_display, reason: "unsafe path".to_owned() });
            return;
        }

        // Open source strictly via `openat(..., O_NOFOLLOW)` anchored to `src_root_fd`.
        let (src_file, resolved_rel, src_meta, followed_symlink) =
            match open_contained_source_file(self.src_root_fd, self.src_canon, rel) {
                Ok(opened) => opened,
                Err(reason) => {
                    self.report.skipped.push(SkippedEntry { path: rel_display, reason });
                    return;
                }
            };

        // If a symlink was followed, require its resolved target to ALSO be
        // ignored and untracked in the source repository (never copy tracked
        // files or metadata via an ignored symlink alias).
        if followed_symlink {
            if !is_safe_relative_path(&resolved_rel) {
                self.report.skipped.push(SkippedEntry {
                    path: rel_display,
                    reason: "symlink points into VCS metadata".to_owned(),
                });
                return;
            }
            match authority.is_ignored_in(self.src_canon, false, &resolved_rel) {
                Ok(true) => {}
                Ok(false) => {
                    self.report.skipped.push(SkippedEntry {
                        path: rel_display,
                        reason: "symlink target is not ignored".to_owned(),
                    });
                    return;
                }
                Err(reason) => {
                    self.report.skipped.push(SkippedEntry { path: rel_display, reason });
                    return;
                }
            }
        }

        // Require the destination path to also be ignored and untracked under
        // the destination worktree's revision (a branch that removed `.env`
        // from `.gitignore` must not receive a stageable secret).
        match authority.is_ignored_in(self.dst_canon, true, rel) {
            Ok(true) => {}
            Ok(false) => {
                self.report.skipped.push(SkippedEntry {
                    path: rel_display,
                    reason: "not ignored in destination worktree".to_owned(),
                });
                return;
            }
            Err(reason) => {
                self.report.skipped.push(SkippedEntry { path: rel_display, reason });
                return;
            }
        }

        // Anchor parent directory traversal/creation strictly to `dst_root_fd`.
        let rel_parent = rel.parent().unwrap_or_else(|| Path::new(""));
        let dst_parent_fd = match open_or_create_dest_parent(self.dst_root_fd, rel_parent) {
            Ok(fd) => fd,
            Err(reason) => {
                self.report.skipped.push(SkippedEntry { path: rel_display, reason });
                return;
            }
        };
        let Some(leaf_os) = rel.file_name() else {
            self.report
                .skipped
                .push(SkippedEntry { path: rel_display, reason: "missing filename".to_owned() });
            return;
        };
        let leaf_cstr = match cstring_os(leaf_os) {
            Ok(c) => c,
            Err(reason) => {
                self.report.skipped.push(SkippedEntry { path: rel_display, reason });
                return;
            }
        };

        // Check existence before checking caps so pre-existing files don't
        // falsely report a cap hit.
        let mut existing_stat: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe {
            libc::fstatat(
                dst_parent_fd.as_raw_fd(),
                leaf_cstr.as_ptr(),
                &mut existing_stat,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } == 0
        {
            self.report
                .skipped
                .push(SkippedEntry { path: rel_display, reason: "already exists".to_owned() });
            return;
        }

        // Enforce file count and total size limits before creating destination.
        if self.report.copied.len() >= self.limits.max_files {
            self.report.limit_reached =
                Some(format!("file limit ({}) reached", self.limits.max_files));
            return;
        }
        let remaining_bytes = self.limits.max_bytes.saturating_sub(self.copied_bytes);
        if src_meta.len() > remaining_bytes {
            self.report.limit_reached =
                Some(format!("size limit ({}) reached", format_bytes(self.limits.max_bytes)));
            return;
        }

        // Create exclusively with initial mode 0600 so secrets are never
        // group/world-readable while being written.
        let mut dst_file = match create_dest_file_at(dst_parent_fd.as_raw_fd(), &leaf_cstr) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                self.report
                    .skipped
                    .push(SkippedEntry { path: rel_display, reason: "already exists".to_owned() });
                return;
            }
            Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
                self.report.skipped.push(SkippedEntry {
                    path: rel_display,
                    reason: "destination is a symlink".to_owned(),
                });
                return;
            }
            Err(error) => {
                self.report
                    .skipped
                    .push(SkippedEntry { path: rel_display, reason: error.to_string() });
                return;
            }
        };

        // Copy with a hard read cap; clean up via `unlinkat` on failure/overflow.
        let copied = match copy_bounded(src_file, &mut dst_file, remaining_bytes) {
            Ok(CopyOutcome::Copied(bytes)) => bytes,
            Ok(CopyOutcome::ExceededLimit) => {
                drop(dst_file);
                unlink_at(dst_parent_fd.as_raw_fd(), &leaf_cstr);
                self.report.limit_reached =
                    Some(format!("size limit ({}) reached", format_bytes(self.limits.max_bytes)));
                return;
            }
            Err(error) => {
                drop(dst_file);
                unlink_at(dst_parent_fd.as_raw_fd(), &leaf_cstr);
                self.report
                    .skipped
                    .push(SkippedEntry { path: rel_display, reason: error.to_string() });
                return;
            }
        };

        // Apply final Unix rwx permissions via `fchmod` on the open descriptor,
        // surfacing any failure instead of silently discarding it.
        let final_mode = src_meta.permissions().mode() & 0o777;
        if let Err(error) = fchmod_file(&dst_file, final_mode) {
            drop(dst_file);
            unlink_at(dst_parent_fd.as_raw_fd(), &leaf_cstr);
            self.report.skipped.push(SkippedEntry {
                path: rel_display,
                reason: format!("could not set permissions: {error}"),
            });
            return;
        }

        self.copied_bytes = self.copied_bytes.saturating_add(copied);
        self.report.copied.push(rel_display);
    }
}

enum CopyOutcome {
    Copied(u64),
    ExceededLimit,
}

fn copy_bounded(mut src: File, dst: &mut File, max_bytes: u64) -> io::Result<CopyOutcome> {
    let mut buf = [0u8; 32 * 1024];
    let mut total: u64 = 0;
    loop {
        let read = src.read(&mut buf)?;
        if read == 0 {
            dst.flush()?;
            return Ok(CopyOutcome::Copied(total));
        }
        let next = total.saturating_add(read as u64);
        if next > max_bytes {
            return Ok(CopyOutcome::ExceededLimit);
        }
        dst.write_all(&buf[..read])?;
        total = next;
    }
}

fn sorted_dir_entries(dir: &Path) -> io::Result<Vec<(String, fs::FileType)>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir)? {
        let Ok(entry) = entry else {
            continue;
        };
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        out.push((name, file_type));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// Ask Git whether `rel` is both ignored and untracked in `repo_dir`.
fn git_is_path_ignored(git: &Tool, repo_dir: &Path, rel: &Path) -> Result<bool, String> {
    let mut stdin = rel.as_os_str().as_bytes().to_vec();
    stdin.push(0);
    let output = git
        .output_with_env_and_stdin(&["check-ignore", "-z", "--stdin"], repo_dir, &[], &stdin)
        .map_err(|error| format!("git check-ignore failed: {error}"))?;
    match output.code {
        0 => Ok(!output.stdout.is_empty()),
        1 => Ok(false),
        code => {
            let detail = output.stderr.trim();
            Err(if detail.is_empty() {
                format!("git check-ignore failed (exit {code})")
            } else {
                format!("git check-ignore failed: {detail}")
            })
        }
    }
}

fn base_gitignores(root: &Path) -> Vec<Gitignore> {
    let mut base = Vec::new();
    let (global_ignore, _) = Gitignore::global();
    if !global_ignore.is_empty() {
        base.push(global_ignore);
    }
    let info_exclude = root.join(".git/info/exclude");
    if info_exclude.is_file() {
        let mut builder = GitignoreBuilder::new(root);
        let _ = builder.add(&info_exclude);
        if let Ok(gi) = builder.build()
            && !gi.is_empty()
        {
            base.push(gi);
        }
    }
    base
}

/// Evaluate whether `rel` is ignored in `root` by loading `.gitignore` files
/// along `rel`'s ancestor directories on top of `base`.
fn is_gitignored_in_tree(root: &Path, base: &[Gitignore], rel: &Path) -> bool {
    let mut stack = base.to_vec();
    let mut current = root.to_path_buf();
    // Root `.gitignore` first, then each parent directory of `rel`.
    let parents: Vec<&OsStr> = rel
        .parent()
        .map(|p| {
            p.components()
                .filter_map(|c| match c {
                    Component::Normal(s) => Some(s),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();

    let load_at = |dir: &Path, stack: &mut Vec<Gitignore>| {
        let gi_path = dir.join(".gitignore");
        if let Ok(meta) = fs::symlink_metadata(&gi_path)
            && meta.file_type().is_file()
        {
            let mut builder = GitignoreBuilder::new(dir);
            let _ = builder.add(&gi_path);
            if let Ok(gi) = builder.build()
                && !gi.is_empty()
            {
                stack.push(gi);
            }
        }
    };

    load_at(&current, &mut stack);
    let abs_file = root.join(rel);
    for comp in &parents {
        current.push(comp);
        if is_gitignored(&stack, &current, true) {
            return true;
        }
        load_at(&current, &mut stack);
    }
    is_gitignored(&stack, &abs_file, false)
}

/// Evaluate a stack of `.gitignore` matchers from deepest directory to root.
fn is_gitignored(stack: &[Gitignore], abs_path: &Path, is_dir: bool) -> bool {
    for matcher in stack.iter().rev() {
        match matcher.matched(abs_path, is_dir) {
            Match::Ignore(_) => return true,
            Match::Whitelist(_) => return false,
            Match::None => {}
        }
    }
    false
}

/// Files currently tracked in Jujutsu's working copy (`@`), without snapshotting,
/// using a NUL-delimited template so filenames with leading/trailing spaces are
/// preserved verbatim. Fails closed on error.
fn jj_tracked_files(jj: &Tool, repo_root: &Path) -> Result<HashSet<PathBuf>, String> {
    let args = [
        "--no-pager",
        "--color=never",
        "file",
        "list",
        "--ignore-working-copy",
        "-T",
        r#"path ++ "\0""#,
    ];
    let (code, stdout, stderr) = jj.output_raw(&args, repo_root).map_err(|error| error.0)?;
    if code != 0 {
        let detail = stderr.trim();
        return Err(if detail.is_empty() {
            format!("jj file list failed (exit {code})")
        } else {
            detail.to_owned()
        });
    }
    let mut tracked = HashSet::new();
    for raw in stdout.split(|&b| b == 0) {
        if raw.is_empty() {
            continue;
        }
        tracked.insert(PathBuf::from(OsStr::from_bytes(raw)));
    }
    Ok(tracked)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vcs::test_support::{git_repo, has, resolver, scratch, sh, tool};
    use std::os::unix::fs::symlink;

    fn make_worktree(repo: &Path, dst: &Path) {
        sh(repo, &format!("git worktree add -q '{}' -b test-wt", dst.display()));
    }

    #[test]
    fn pattern_matching_comments_globs_directories_and_negation() {
        let (_guard, root) = scratch();
        let repo = git_repo(&root, "app");
        fs::write(
            repo.join(".gitignore"),
            ".env\n.env.*\nconfig/\ncerts/\nprivate/\n*.local.json\n",
        )
        .unwrap();
        fs::write(
            repo.join(".worktreeinclude"),
            "# Environment files\n\
             .env\n\
             .env.local\n\
             *.env\n\
             !private/\n\
             \n\
             # Directory with negation\n\
             config/local/\n\
             !config/local/prod.json\n\
             \n\
             # Glob pattern\n\
             certs/*.pem\n\
             !certs/secret.pem\n",
        )
        .unwrap();
        sh(&repo, "git add .gitignore .worktreeinclude && git commit -q -m setup");

        fs::write(repo.join(".env"), "KEY=1\n").unwrap();
        fs::write(repo.join(".env.local"), "LOCAL=1\n").unwrap();
        fs::write(repo.join(".env.other"), "OTHER=1\n").unwrap();
        fs::create_dir_all(repo.join("packages/web")).unwrap();
        fs::write(repo.join("packages/web/.env"), "WEB=1\n").unwrap();
        fs::create_dir_all(repo.join("private")).unwrap();
        fs::write(repo.join("private/credentials.env"), "NO_COPY=1\n").unwrap();
        fs::create_dir_all(repo.join("config/local")).unwrap();
        fs::write(repo.join("config/local/dev.json"), "{}\n").unwrap();
        fs::write(repo.join("config/local/prod.json"), "{\"prod\":true}\n").unwrap();
        fs::create_dir_all(repo.join("certs")).unwrap();
        fs::write(repo.join("certs/dev.pem"), "CERT\n").unwrap();
        fs::write(repo.join("certs/secret.pem"), "SECRET\n").unwrap();

        let dst = root.join("wt");
        make_worktree(&repo, &dst);

        let report =
            copy_worktree_includes(&repo, &dst, VcsType::Git, &tool("git"), CopyLimits::default())
                .unwrap();

        assert_eq!(
            report.copied,
            [".env", ".env.local", "certs/dev.pem", "config/local/dev.json", "packages/web/.env"]
        );
        assert_eq!(report.skipped, Vec::<SkippedEntry>::new());
        assert_eq!(report.limit_reached, None);

        assert!(!dst.join("private/credentials.env").exists(), "!private/ must exclude child glob");
        assert!(!dst.join("config/local/prod.json").exists(), "negated file must not be copied");
        assert!(!dst.join("certs/secret.pem").exists(), "negated glob must not be copied");
        assert_eq!(report.summary().as_deref(), Some("Copied 5 files from .worktreeinclude"));
    }

    #[test]
    fn only_ignored_untracked_files_are_copied() {
        let (_guard, root) = scratch();
        let repo = git_repo(&root, "app");
        fs::write(repo.join(".gitignore"), ".env\nforce-tracked.txt\n").unwrap();
        fs::write(repo.join(".worktreeinclude"), "*.txt\n.env\n").unwrap();
        fs::write(repo.join("force-tracked.txt"), "committed\n").unwrap();
        sh(
            &repo,
            "git add .gitignore .worktreeinclude && git add -f force-tracked.txt && git commit -q -m setup",
        );

        fs::write(repo.join("force-tracked.txt"), "dirty-in-main\n").unwrap();
        fs::write(repo.join("untracked.txt"), "not-ignored\n").unwrap();
        fs::write(repo.join(".env"), "OK=1\n").unwrap();

        let dst = root.join("wt");
        make_worktree(&repo, &dst);

        let report =
            copy_worktree_includes(&repo, &dst, VcsType::Git, &tool("git"), CopyLimits::default())
                .unwrap();

        assert_eq!(report.copied, [".env"]);
        assert!(dst.join(".env").exists());
        assert!(!dst.join("untracked.txt").exists(), "non-ignored untracked file must not copy");
        assert_eq!(
            fs::read_to_string(dst.join("force-tracked.txt")).unwrap(),
            "committed\n",
            "tracked file must not be overwritten"
        );
    }

    #[test]
    fn skips_file_when_destination_branch_does_not_ignore_it() {
        let (_guard, root) = scratch();
        let repo = git_repo(&root, "app");
        fs::write(repo.join(".gitignore"), ".env\n.env.local\n").unwrap();
        fs::write(repo.join(".worktreeinclude"), ".env\n.env.local\n").unwrap();
        sh(&repo, "git add .gitignore .worktreeinclude && git commit -q -m setup");

        // Create a target branch that stops ignoring `.env` (keeps `.env.local`).
        sh(&repo, "git checkout -q -b drop-env-ignore");
        fs::write(repo.join(".gitignore"), ".env.local\n").unwrap();
        sh(&repo, "git add .gitignore && git commit -q -m drop-ignore");
        sh(&repo, "git checkout -q main");

        fs::write(repo.join(".env"), "SECRET=1\n").unwrap();
        fs::write(repo.join(".env.local"), "LOCAL=1\n").unwrap();

        let dst = root.join("wt-divergent");
        sh(&repo, &format!("git worktree add -q '{}' drop-env-ignore", dst.display()));

        let report =
            copy_worktree_includes(&repo, &dst, VcsType::Git, &tool("git"), CopyLimits::default())
                .unwrap();

        assert_eq!(report.copied, [".env.local"]);
        assert!(
            !dst.join(".env").exists(),
            "must not copy into destination where .env is unignored"
        );
        assert!(
            report
                .skipped
                .iter()
                .any(|s| s.path == ".env" && s.reason.contains("not ignored in destination"))
        );
    }

    #[test]
    fn refuses_parent_traversal_absolute_patterns_and_git_metadata() {
        let (_guard, root) = scratch();
        let repo = git_repo(&root, "app");
        fs::write(root.join("outside.secret"), "TOP_SECRET").unwrap();
        fs::write(repo.join(".gitignore"), ".env\n").unwrap();
        fs::write(
            repo.join(".worktreeinclude"),
            "../outside.secret\n\
             sub/../../outside.secret\n\
             /etc/passwd\n\
             /.env\n\
             C:\\Windows\\win.ini\n\
             .git/config\n\
             .jj/repo\n\
             .env\n",
        )
        .unwrap();
        sh(&repo, "git add .gitignore .worktreeinclude && git commit -q -m setup");
        fs::write(repo.join(".env"), "SAFE=1\n").unwrap();

        let dst = root.join("wt");
        make_worktree(&repo, &dst);

        let report =
            copy_worktree_includes(&repo, &dst, VcsType::Git, &tool("git"), CopyLimits::default())
                .unwrap();

        assert_eq!(report.copied, [".env"]);
        assert_eq!(report.skipped.len(), 7);
        assert!(
            report.skipped.iter().any(|s| s.path == "../outside.secret" && s.reason.contains(".."))
        );
        assert!(
            report.skipped.iter().any(|s| s.path == "/etc/passwd" && s.reason.contains("absolute"))
        );
        assert!(report.skipped.iter().any(|s| s.path == "/.env" && s.reason.contains("absolute")));
        assert!(report.skipped.iter().any(|s| s.path == ".git/config" && s.reason.contains("VCS")));
        assert!(report.skipped.iter().any(|s| s.path == ".jj/repo" && s.reason.contains("VCS")));
        assert!(dst.join(".git").is_file(), "worktree .git pointer must stay untouched");
    }

    #[test]
    fn refuses_escaping_symlinks_metadata_aliases_tracked_aliases_and_dest_symlinks() {
        let (_guard, root) = scratch();
        let repo = git_repo(&root, "app");
        let outside_file = root.join("outside.txt");
        fs::write(&outside_file, "SECRET").unwrap();
        let outside_dir = root.join("outside-dir");
        fs::create_dir_all(&outside_dir).unwrap();
        fs::write(outside_dir.join("inside.env"), "SECRET_DIR").unwrap();

        fs::write(repo.join(".gitignore"), "*.env\ndirlink/\ndst-escape/\n").unwrap();
        fs::write(repo.join(".worktreeinclude"), "*.env\ndirlink/**\ndst-escape/**\n").unwrap();
        sh(&repo, "git add .gitignore .worktreeinclude && git commit -q -m setup");

        fs::write(repo.join("real.env"), "REAL=1\n").unwrap();
        symlink(&outside_file, repo.join("escape.env")).unwrap();
        symlink(Path::new("does-not-exist.env"), repo.join("broken.env")).unwrap();
        symlink(&outside_dir, repo.join("dirlink")).unwrap();
        // In-tree alias to an ordinary ignored file: allowed.
        symlink(repo.join("real.env"), repo.join("in-tree-link.env")).unwrap();
        // In-tree alias to `.git/config`: refused!
        symlink(Path::new(".git/config"), repo.join("git-meta-alias.env")).unwrap();
        // In-tree alias to a tracked file (`file.txt`): refused!
        symlink(Path::new("file.txt"), repo.join("tracked-alias.env")).unwrap();

        fs::create_dir_all(repo.join("dst-escape")).unwrap();
        fs::write(repo.join("dst-escape/a.env"), "PAYLOAD").unwrap();

        let dst = root.join("wt");
        make_worktree(&repo, &dst);
        symlink(&outside_dir, dst.join("dst-escape")).unwrap();

        let report =
            copy_worktree_includes(&repo, &dst, VcsType::Git, &tool("git"), CopyLimits::default())
                .unwrap();

        assert_eq!(report.copied, ["in-tree-link.env", "real.env"]);
        assert!(!dst.join("escape.env").exists());
        assert!(!dst.join("broken.env").exists());
        assert!(!dst.join("dirlink").exists());
        assert!(!dst.join("git-meta-alias.env").exists(), "must refuse symlink to .git/config");
        assert!(!dst.join("tracked-alias.env").exists(), "must refuse symlink to tracked file");
        assert!(
            !outside_dir.join("a.env").exists(),
            "must never write through destination symlink"
        );
        assert!(
            report.skipped.iter().any(|s| s.path == "escape.env" && s.reason.contains("outside"))
        );
        assert!(
            report.skipped.iter().any(|s| s.path == "broken.env" && s.reason.contains("broken"))
        );
        assert!(
            report
                .skipped
                .iter()
                .any(|s| s.path == "git-meta-alias.env" && s.reason.contains("VCS"))
        );
        assert!(
            report
                .skipped
                .iter()
                .any(|s| s.path == "tracked-alias.env" && s.reason.contains("not ignored"))
        );
        assert!(
            report.skipped.iter().any(|s| s.path == "dst-escape/a.env"
                && (s.reason.contains("symlink") || s.reason.contains("symbolic link"))),
            "unexpected skipped reasons: {:?}",
            report.skipped
        );
        // Also verify FD-anchored destination parent walk directly rejects symlink parents.
        let dst_fd = open_dir_fd(&dst).unwrap();
        let err = open_or_create_dest_parent(dst_fd.as_raw_fd(), Path::new("dst-escape"))
            .expect_err("FD-anchored parent walk must reject destination symlink");
        assert!(err.contains("symlink"), "unexpected error: {err}");
    }

    #[test]
    fn refuses_worktreeinclude_file_that_symlinks_outside_repo_or_into_git() {
        let (_guard, root) = scratch();
        let repo = git_repo(&root, "app");
        let outside_include = root.join("evil-include");
        fs::write(&outside_include, ".env\n").unwrap();
        fs::write(repo.join(".gitignore"), ".env\n").unwrap();
        sh(&repo, "git add .gitignore && git commit -q -m setup");
        fs::write(repo.join(".env"), "NO=1\n").unwrap();
        symlink(&outside_include, repo.join(".worktreeinclude")).unwrap();

        let dst = root.join("wt");
        make_worktree(&repo, &dst);

        let report =
            copy_worktree_includes(&repo, &dst, VcsType::Git, &tool("git"), CopyLimits::default())
                .unwrap();

        assert!(report.copied.is_empty());
        assert!(!dst.join(".env").exists());
        assert_eq!(report.skipped.len(), 1);
        assert_eq!(report.skipped[0].path, ".worktreeinclude");
        assert!(report.skipped[0].reason.contains("outside"));

        // Also refuse `.worktreeinclude` symlinking into `.git`.
        fs::remove_file(repo.join(".worktreeinclude")).unwrap();
        symlink(Path::new(".git/config"), repo.join(".worktreeinclude")).unwrap();
        let report2 =
            copy_worktree_includes(&repo, &dst, VcsType::Git, &tool("git"), CopyLimits::default())
                .unwrap();
        assert!(report2.copied.is_empty());
        assert!(report2.skipped[0].reason.contains("VCS"));
    }

    #[test]
    fn never_overwrites_existing_files_creates_as_0600_and_preserves_modes() {
        let (_guard, root) = scratch();
        let repo = git_repo(&root, "app");
        fs::write(repo.join(".gitignore"), ".env\nsecret.env\nrun.sh\n").unwrap();
        fs::write(repo.join(".worktreeinclude"), ".env\nsecret.env\nrun.sh\n").unwrap();
        sh(&repo, "git add .gitignore .worktreeinclude && git commit -q -m setup");

        fs::write(repo.join(".env"), "FROM_MAIN=1\n").unwrap();
        fs::write(repo.join("secret.env"), "PRIVATE=1\n").unwrap();
        fs::write(repo.join("run.sh"), "#!/bin/sh\necho hi\n").unwrap();
        fs::set_permissions(repo.join(".env"), fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(repo.join("secret.env"), fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(repo.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();

        // Directly verify `create_dest_file_at` creates files with 0600 before
        // any bytes are written or `fchmod` runs.
        let dst = root.join("wt");
        make_worktree(&repo, &dst);
        {
            let dir_fd = open_dir_fd(&dst).unwrap();
            let probe_name = CString::new("mode-probe.tmp").unwrap();
            let probe = create_dest_file_at(dir_fd.as_raw_fd(), &probe_name).unwrap();
            let initial_mode = probe.metadata().unwrap().permissions().mode() & 0o777;
            assert_eq!(initial_mode, 0o600, "newly created dest file must start 0600");
            drop(probe);
            unlink_at(dir_fd.as_raw_fd(), &probe_name);
        }

        // Pre-create `.env` in destination so it must not be overwritten.
        fs::write(dst.join(".env"), "EXISTING=1\n").unwrap();

        let report =
            copy_worktree_includes(&repo, &dst, VcsType::Git, &tool("git"), CopyLimits::default())
                .unwrap();

        assert_eq!(report.copied, ["run.sh", "secret.env"]);
        assert_eq!(fs::read_to_string(dst.join(".env")).unwrap(), "EXISTING=1\n");
        assert!(report.skipped.iter().any(|s| s.path == ".env" && s.reason == "already exists"));
        assert_eq!(fs::metadata(dst.join("run.sh")).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(
            fs::metadata(dst.join("secret.env")).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn enforces_file_count_and_total_byte_caps() {
        let (_guard, root) = scratch();
        let repo = git_repo(&root, "app");
        fs::write(repo.join(".gitignore"), "big/\n").unwrap();
        fs::write(repo.join(".worktreeinclude"), "big/\n").unwrap();
        sh(&repo, "git add .gitignore .worktreeinclude && git commit -q -m setup");

        fs::create_dir_all(repo.join("big")).unwrap();
        for i in 0..5 {
            fs::write(repo.join(format!("big/f{i}.dat")), vec![b'x'; 100]).unwrap();
        }

        let dst1 = root.join("wt1");
        make_worktree(&repo, &dst1);
        let report1 = copy_worktree_includes(
            &repo,
            &dst1,
            VcsType::Git,
            &tool("git"),
            CopyLimits { max_files: 2, max_bytes: 10_000 },
        )
        .unwrap();
        assert_eq!(report1.copied.len(), 2);
        assert_eq!(report1.limit_reached.as_deref(), Some("file limit (2) reached"));
        assert!(report1.summary().unwrap().contains("file limit (2) reached"));

        let dst2 = root.join("wt2");
        sh(&repo, &format!("git worktree add -q '{}' -b test-wt2", dst2.display()));
        let report2 = copy_worktree_includes(
            &repo,
            &dst2,
            VcsType::Git,
            &tool("git"),
            CopyLimits { max_files: 100, max_bytes: 250 },
        )
        .unwrap();
        assert_eq!(report2.copied.len(), 2);
        assert_eq!(report2.limit_reached.as_deref(), Some("size limit (250 B) reached"));
        assert!(report2.summary().unwrap().contains("size limit"));
    }

    #[test]
    fn prunes_nested_destination_worktree_under_ignored_source_directory() {
        let (_guard, root) = scratch();
        let repo = git_repo(&root, "app");
        fs::write(repo.join(".gitignore"), ".worktrees/\n.env\n").unwrap();
        fs::write(repo.join(".worktreeinclude"), "*\n").unwrap();
        sh(&repo, "git add .gitignore .worktreeinclude && git commit -q -m setup");
        fs::write(repo.join(".env"), "TOP=1\n").unwrap();

        let nested_dst = repo.join(".worktrees/nested");
        fs::create_dir_all(nested_dst.parent().unwrap()).unwrap();
        make_worktree(&repo, &nested_dst);

        let report = copy_worktree_includes(
            &repo,
            &nested_dst,
            VcsType::Git,
            &tool("git"),
            CopyLimits::default(),
        )
        .unwrap();

        assert_eq!(report.copied, [".env"]);
        assert!(
            !nested_dst.join(".worktrees").exists(),
            "must not copy nested worktree into itself"
        );
    }

    #[test]
    fn missing_or_comment_only_worktreeinclude_produces_no_report() {
        let (_guard, root) = scratch();
        let repo = git_repo(&root, "app");
        let dst = root.join("wt");
        make_worktree(&repo, &dst);

        assert_eq!(
            copy_worktree_includes(&repo, &dst, VcsType::Git, &tool("git"), CopyLimits::default()),
            None
        );

        fs::write(repo.join(".worktreeinclude"), "# just a comment\n\n").unwrap();
        assert_eq!(
            copy_worktree_includes(&repo, &dst, VcsType::Git, &tool("git"), CopyLimits::default()),
            None
        );
    }

    #[test]
    fn copies_ignored_files_for_jj_workspaces_and_fails_closed_on_jj_error() {
        if !has("jj") {
            eprintln!("skipped: jj is not installed");
            return;
        }
        let (_guard, root) = scratch();
        let repo = root.join("jj-app");
        fs::create_dir_all(&repo).unwrap();
        sh(
            &repo,
            "jj --quiet git init . && printf '.env\\nlocal/\\n' > .gitignore && printf '.env\\n*.txt\\nlocal/\\n!local/skip.txt\\n' > .worktreeinclude && echo tracked > ' spaced.txt' && jj --quiet describe -m first && jj --quiet bookmark create main -r @ && jj --quiet new",
        );
        fs::write(repo.join(".env"), "JJ_ENV=1\n").unwrap();
        fs::create_dir_all(repo.join("local")).unwrap();
        fs::write(repo.join("local/ok.txt"), "ok\n").unwrap();
        fs::write(repo.join("local/skip.txt"), "skip\n").unwrap();

        let dst = root.join("jj-ws");
        sh(&repo, &format!("jj --quiet workspace add '{}' --name feature", dst.display()));

        let report =
            copy_worktree_includes(&repo, &dst, VcsType::Jj, &tool("jj"), CopyLimits::default())
                .unwrap();

        assert_eq!(report.copied, [".env", "local/ok.txt"]);
        assert_eq!(fs::read_to_string(dst.join(".env")).unwrap(), "JJ_ENV=1\n");
        assert_eq!(fs::read_to_string(dst.join("local/ok.txt")).unwrap(), "ok\n");
        assert!(!dst.join("local/skip.txt").exists());
        assert_eq!(fs::read_to_string(dst.join(" spaced.txt")).unwrap(), "tracked\n");

        // Failing `jj file list` must fail closed and copy nothing.
        let dst2 = root.join("jj-ws-fail");
        sh(&repo, &format!("jj --quiet workspace add '{}' --name fail-ws", dst2.display()));
        let bad_jj = Tool::new("jj", Some("/usr/bin/false".into()), resolver());
        let fail_report =
            copy_worktree_includes(&repo, &dst2, VcsType::Jj, &bad_jj, CopyLimits::default())
                .unwrap();
        assert!(fail_report.copied.is_empty());
        assert!(!dst2.join(".env").exists());
        assert!(fail_report.skipped.iter().any(|s| s.reason.contains("tracked jj files")));
    }
}
