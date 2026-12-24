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
//! - Treat a single leading `/` as repository-root-anchored (matching gitignore,
//!   Claude Code, and Codex semantics), while refusing `..` segments (including
//!   `/../`), backslashes (other than leading `\#`/`\!` marker escapes),
//!   Windows drive prefixes, double leading `//`, and `.git`/`.jj` segments,
//!   recording any refused pattern as skipped.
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

use std::collections::{BTreeSet, HashSet, VecDeque};
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Component, Path, PathBuf};

use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use serde::{Deserialize, Serialize};

use crate::types::VcsType;
use crate::vcs::Tool;

/// Name of the include file at the repository root.
pub const WORKTREE_INCLUDE_FILE: &str = ".worktreeinclude";

/// Skip reason recorded when a matched `.worktreeinclude` file already exists
/// in the destination worktree (shared with CLI/UI discrepancy formatting).
pub const SKIP_REASON_ALREADY_EXISTS: &str = "already exists";

/// Default maximum number of files copied from `.worktreeinclude`.
pub const DEFAULT_MAX_FILES: usize = 500;

/// Default maximum total bytes copied from `.worktreeinclude` (50 MiB).
pub const DEFAULT_MAX_BYTES: u64 = 50 * 1024 * 1024;

/// Maximum size of `.worktreeinclude` itself (1 MiB).
const MAX_INCLUDE_FILE_BYTES: u64 = 1024 * 1024;

/// Maximum symlink hops resolved inside the source checkout.
const MAX_SYMLINK_HOPS: usize = 16;

/// Maximum detailed skipped entries retained on [`WorktreeIncludeReport`].
/// Additional skips are still counted in `skipped_overflow`.
const MAX_SKIPPED_DETAILS: usize = 100;

/// Maximum paths passed to one `git check-ignore -z --stdin` invocation.
const GIT_CHECK_IGNORE_CHUNK: usize = 512;

fn is_zero(n: &usize) -> bool {
    *n == 0
}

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
    /// Count of additional skipped entries omitted once `skipped` reached its
    /// retention cap.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub skipped_overflow: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_reached: Option<String>,
}

impl WorktreeIncludeReport {
    /// Record one skipped item, capping retained detail rows while still
    /// counting every skipped item accurately.
    pub fn record_skip(&mut self, path: impl Into<String>, reason: impl Into<String>) {
        if self.skipped.len() < MAX_SKIPPED_DETAILS {
            self.skipped.push(SkippedEntry { path: path.into(), reason: reason.into() });
        } else {
            self.skipped_overflow = self.skipped_overflow.saturating_add(1);
        }
    }

    /// Total number of skipped items (retained details + overflow).
    pub fn total_skipped(&self) -> usize {
        self.skipped.len().saturating_add(self.skipped_overflow)
    }

    /// True when nothing was copied, nothing was skipped, and no limit was hit.
    pub fn is_empty(&self) -> bool {
        self.copied.is_empty() && self.total_skipped() == 0 && self.limit_reached.is_none()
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
        let total_skipped = self.total_skipped();
        if total_skipped > 0 {
            let shown: Vec<String> = self
                .skipped
                .iter()
                .take(3)
                .map(|entry| format!("{}: {}", entry.path, entry.reason))
                .collect();
            let mut detail = shown.join(", ");
            if total_skipped > shown.len() {
                detail.push_str(&format!(", +{} more", total_skipped - shown.len()));
            }
            if parts.is_empty() {
                parts.push(format!("{WORKTREE_INCLUDE_FILE}: skipped {total_skipped} ({detail})"));
            } else {
                parts.push(format!("skipped {total_skipped} ({detail})"));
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
///
/// A single leading `/` is accepted as repository-root-anchored (standard
/// `.gitignore` semantics, matching Claude Code and Codex), while `..`
/// segments (including `/../`), backslashes (except leading `\#`/`\!`
/// marker escapes), Windows drive prefixes, double leading `//`, and
/// `.git`/`.jj` segments are refused.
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
    let (anchored, body) = match inner.strip_prefix('/') {
        Some(rest) => {
            if rest.is_empty() || rest.starts_with('/') {
                return Err("invalid root-anchored pattern");
            }
            (true, rest)
        }
        None => (false, inner),
    };
    let is_windows_drive = |text: &str| {
        let b = text.as_bytes();
        b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
    };
    let unescaped = unescape_gitignore(body);
    if is_windows_drive(inner) || is_windows_drive(body) || is_windows_drive(&unescaped) {
        return Err("drive-prefixed pattern refused");
    }
    // Allow gitignore backslash escapes ONLY for a leading `#` or `!` marker
    // when unanchored (e.g. `\#notes`, `\!important.env`); refuse every other
    // backslash (Windows path separators, UNC `\\...`, `\/...`, `/\...`, etc.).
    let rest_after_escape = if !anchored && (body.starts_with("\\#") || body.starts_with("\\!")) {
        &body[2..]
    } else {
        body
    };
    if rest_after_escape.contains('\\') {
        return Err("backslash pattern refused");
    }
    let has_parent_segment = |text: &str| text.split('/').any(|segment| segment == "..");
    if has_parent_segment(body) || has_parent_segment(&unescaped) {
        return Err("'..' pattern refused");
    }
    let has_vcs_metadata =
        |text: &str| text.split('/').any(|segment| matches!(segment, ".git" | ".jj"));
    if has_vcs_metadata(body) || has_vcs_metadata(&unescaped) {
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
    fn matches(&self, virtual_path: &Path, is_dir: bool) -> bool {
        matches!(self.matcher.matched(virtual_path, is_dir), Match::Ignore(_))
    }
}

/// Compiled `.worktreeinclude` rules.
struct IncludeMatcher {
    root: PathBuf,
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
                let (anchored, body) = match trimmed.strip_prefix('/') {
                    Some(rest) => (true, rest.trim_end_matches('/')),
                    None => (false, trimmed.trim_end_matches('/')),
                };
                if anchored {
                    let first = body.split('/').next().unwrap_or("");
                    let has_glob = first.contains(['*', '?', '[', '\\']);
                    if has_glob || first.is_empty() {
                        can_match_anywhere = true;
                    } else {
                        anchored_prefixes.push(first.to_owned());
                    }
                } else if let Some((first, _)) = body.split_once('/') {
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

        Self {
            root: root.to_path_buf(),
            rules,
            has_positive_rules,
            can_match_anywhere,
            anchored_prefixes,
        }
    }

    /// Whether a file at `rel_path` (relative to the repository root) is
    /// included by `.worktreeinclude`.
    ///
    /// Evaluates rules in reverse file order (last matching rule wins), checking
    /// both the file itself and every ancestor directory against each rule so:
    /// - `config/local/` followed by `!config/local/prod.json` excludes `prod.json`,
    /// - `*.env` followed by `!private/` excludes `private/credentials.env`,
    /// - `/.env` matches only `.env` at the repository root (not `sub/.env`), and
    /// - a later positive rule `private/ok.env` re-includes `private/ok.env`.
    fn is_file_included(&self, rel_path: &Path) -> bool {
        let abs_file = self.root.join(rel_path);
        for rule in self.rules.iter().rev() {
            let matched = rule.matches(&abs_file, false)
                || rel_path
                    .ancestors()
                    .skip(1)
                    .filter(|ancestor| !ancestor.as_os_str().is_empty())
                    .any(|ancestor| rule.matches(&self.root.join(ancestor), true));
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
                .any(|ancestor| rule.matches(&self.root.join(ancestor), true));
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

/// Filesystem identity (`st_dev`, `st_ino`) of a pinned root directory FD.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct DirIdentity {
    dev: libc::dev_t,
    ino: libc::ino_t,
}

/// POSIX mode (`0o777`), owner UID (`st_uid`), and group ownership (`st_gid`)
/// of a directory or file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DirPerm {
    mode: u32,
    uid: u32,
    gid: u32,
}

impl DirPerm {
    // `st_mode` is a u16 on macOS and a u32 on Linux.
    #[allow(clippy::unnecessary_cast)]
    fn from_stat(st: &libc::stat) -> Self {
        Self { mode: (st.st_mode as u32) & 0o777, uid: st.st_uid, gid: st.st_gid }
    }

    fn from_meta(m: &fs::Metadata) -> Self {
        Self { mode: m.permissions().mode() & 0o777, uid: m.uid(), gid: m.gid() }
    }
}

/// Effective traversal predicate of a directory chain for a specific user
/// (`Some(uid)`) or for a generic user whose UID matches no directory owner in
/// either chain (`None`), under exact POSIX DAC rules:
/// - If `uid == Some(d.uid)`: allowed iff `(d.mode & 0o100) != 0`.
/// - Otherwise: if `u ∈ d.gid`, allowed iff `(d.mode & 0o010) != 0`;
///   if `u ∉ d.gid`, allowed iff `(d.mode & 0o001) != 0`.
#[derive(Clone, Debug, PartialEq, Eq)]
enum DirTraversal {
    /// No user matching this predicate can traverse the chain.
    Blocked,
    /// User can traverse iff they belong to every group in `required_groups`
    /// and to no group in `denied_groups`.
    Constrained { required_groups: BTreeSet<u32>, denied_groups: BTreeSet<u32> },
}

fn effective_traversal_for_uid(dirs: &[DirPerm], uid: Option<u32>) -> DirTraversal {
    let mut required_groups = BTreeSet::new();
    let mut denied_groups = BTreeSet::new();
    for dir in dirs {
        if uid == Some(dir.uid) {
            if (dir.mode & 0o100) == 0 {
                return DirTraversal::Blocked;
            }
            continue;
        }
        let group_x = (dir.mode & 0o010) != 0;
        let other_x = (dir.mode & 0o001) != 0;
        match (group_x, other_x) {
            (false, false) => return DirTraversal::Blocked,
            (true, true) => {}
            (true, false) => {
                required_groups.insert(dir.gid);
            }
            (false, true) => {
                denied_groups.insert(dir.gid);
            }
        }
    }
    if !required_groups.is_disjoint(&denied_groups) {
        return DirTraversal::Blocked;
    }
    DirTraversal::Constrained { required_groups, denied_groups }
}

fn traversal_is_subset(src_trav: &DirTraversal, dst_trav: &DirTraversal) -> bool {
    match (src_trav, dst_trav) {
        (_, DirTraversal::Blocked) => true,
        (DirTraversal::Blocked, _) => false,
        (
            DirTraversal::Constrained { required_groups: req_s, denied_groups: den_s },
            DirTraversal::Constrained { required_groups: req_d, denied_groups: den_d },
        ) => req_s.is_subset(req_d) && den_s.is_subset(den_d),
    }
}

/// True when POSIX group bits differ from other bits on a file or directory,
/// meaning `st_gid` changes which non-owner users have access.
fn group_bits_affect_access(mode: u32) -> bool {
    ((mode >> 3) & 0o7) != (mode & 0o7)
}

/// Verify that the destination directory chain (`dst_dirs`) does not permit
/// traversal by ANY non-root user (other than `euid`, who owns the copy) who
/// could not traverse `src_dirs`, whenever the file grants any non-owner
/// permission bits (`mode & 0o077 != 0`).
///
/// Exhaustively covers:
/// 1. Generic users whose UID does not match any directory owner (`uid = None`), AND
/// 2. Every specific non-root, non-`euid` owner UID appearing in `src_dirs` or
///    `dst_dirs` (catching e.g. a destination ancestor owned by Bob `0770/group A`
///    where Bob outside group A can traverse as owner while Alice's source
///    ancestor `0750/group A` blocked Bob).
fn check_dest_traversal_policy_for_euid(
    src_dirs: &[DirPerm],
    src_file_mode: u32,
    dst_dirs: &[DirPerm],
    euid: u32,
) -> Result<(), &'static str> {
    if (src_file_mode & 0o077) == 0 {
        return Ok(());
    }
    if !traversal_is_subset(
        &effective_traversal_for_uid(src_dirs, None),
        &effective_traversal_for_uid(dst_dirs, None),
    ) {
        return Err(
            "destination directory permissions or ownership are broader than source directory",
        );
    }
    let mut owner_uids = BTreeSet::new();
    for dir in src_dirs.iter().chain(dst_dirs.iter()) {
        if dir.uid != euid && dir.uid != 0 {
            owner_uids.insert(dir.uid);
        }
    }
    for uid in owner_uids {
        if !traversal_is_subset(
            &effective_traversal_for_uid(src_dirs, Some(uid)),
            &effective_traversal_for_uid(dst_dirs, Some(uid)),
        ) {
            return Err(
                "destination directory permissions or ownership are broader than source directory",
            );
        }
    }
    Ok(())
}

fn check_dest_traversal_policy(
    src_dirs: &[DirPerm],
    src_file_mode: u32,
    dst_dirs: &[DirPerm],
) -> Result<(), &'static str> {
    let euid = unsafe { libc::geteuid() };
    check_dest_traversal_policy_for_euid(src_dirs, src_file_mode, dst_dirs, euid)
}

/// Verify that when `src_file`'s group bits differ from its other bits (e.g.
/// `0640` or `0664`), the staged destination file carries the exact same
/// `st_gid` so a different group cannot read or modify it.
fn check_staged_file_gid(src_file: DirPerm, staged_file_gid: u32) -> Result<(), &'static str> {
    if group_bits_affect_access(src_file.mode) && staged_file_gid != src_file.gid {
        return Err("destination file group ownership differs from source");
    }
    Ok(())
}

#[cfg(test)]
fn check_dest_access_policy_for_euid(
    src_dirs: &[DirPerm],
    src_file: DirPerm,
    dst_dirs: &[DirPerm],
    staged_file_gid: u32,
    euid: u32,
) -> Result<(), &'static str> {
    check_dest_traversal_policy_for_euid(src_dirs, src_file.mode, dst_dirs, euid)?;
    check_staged_file_gid(src_file, staged_file_gid)
}

fn fstat_fd(fd: RawFd) -> io::Result<libc::stat> {
    let mut stat_buf: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstat(fd, &mut stat_buf) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(stat_buf)
}

fn dup_fd_cloexec(fd: RawFd) -> io::Result<OwnedFd> {
    let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if dup < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(dup) })
}

#[cfg(test)]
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

/// Validated, symlink-free directory handle for a worktree root or its parent.
pub(crate) struct PinnedDir {
    fd: OwnedFd,
    /// Validated handle to the parent directory of `fd`, used for same-FS
    /// staging when outside any VCS checkout without reopening any pathname.
    parent_fd: Option<OwnedFd>,
    canon_path: PathBuf,
    id: DirIdentity,
    perm: DirPerm,
    /// `(mode, gid)` of every ancestor directory strictly above `canon_path`
    /// (from `/` down to `canon_path.parent()`). `None` marks an ancestor whose
    /// metadata could not be read, treated conservatively (`0700` for source,
    /// `0777` for destination) during traversal comparisons.
    ancestor_perms: Vec<Option<DirPerm>>,
}

/// Expected identity of a destination worktree/workspace created immediately
/// prior to copying `.worktreeinclude` files, preventing a substituted sibling
/// checkout (even one moved via `git worktree move`) from receiving credentials.
#[derive(Clone, Debug, Default)]
pub(crate) struct ExpectedWorktreeIdentity<'a> {
    /// Expected worktree/workspace name (checked against the directory leaf
    /// and, for Jujutsu, against the workspace name recorded in `.jj`).
    pub(crate) workspace_name: Option<&'a str>,
    /// Expected `HEAD^{commit}` OID (for Git pull-request checkouts).
    pub(crate) head_oid: Option<&'a str>,
    /// Pre-reserved destination directory inode `(st_dev, st_ino)` created
    /// atomically before `git worktree add` / `jj workspace add` ran.
    pub(crate) expected_dir_id: Option<DirIdentity>,
    /// Git worktree admin directory identities (`.git/worktrees/*`) that
    /// ALREADY existed before this creation request started; the destination's
    /// registered `<gitdir>` must NOT be in this set.
    pub(crate) pre_existing_gitdirs: Option<&'a HashSet<DirIdentity>>,
}

impl PinnedDir {
    pub(crate) fn id(&self) -> DirIdentity {
        self.id
    }

    /// Atomically reserve a new empty child directory `name` inside this pinned
    /// parent via `mkdirat(self.fd, name, 0o777)` (subject to process umask)
    /// and immediately pin its exact `(st_dev, st_ino)` before VCS creation
    /// populates it. Returns `Ok(None)` if `name` already exists so the VCS
    /// provider reports its normal already-exists error.
    pub(crate) fn reserve_empty_child(&self, name: &OsStr) -> Result<Option<Self>, String> {
        if name.is_empty() || name == "." || name == ".." || name.as_bytes().contains(&b'/') {
            return Err("invalid child directory name".to_owned());
        }
        let cname = cstring_os(name)?;
        let rc = unsafe { libc::mkdirat(self.fd.as_raw_fd(), cname.as_ptr(), 0o777) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::AlreadyExists {
                return Ok(None);
            }
            return Err(err.to_string());
        }
        match self.open_child(name) {
            Ok(child) => Ok(Some(child)),
            Err(err) => {
                unsafe {
                    libc::unlinkat(self.fd.as_raw_fd(), cname.as_ptr(), libc::AT_REMOVEDIR);
                }
                Err(err)
            }
        }
    }

    /// Remove an empty child directory `name` inside this pinned parent (used
    /// to clean up a pre-reserved directory if VCS creation fails).
    pub(crate) fn remove_empty_child(&self, name: &OsStr) {
        if let Ok(cname) = cstring_os(name) {
            unsafe {
                libc::unlinkat(self.fd.as_raw_fd(), cname.as_ptr(), libc::AT_REMOVEDIR);
            }
        }
    }

    /// Open a direct child directory `name` strictly inside this pinned parent
    /// via `openat(self.fd, name, O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)` without
    /// traversing any multi-component pathname.
    pub(crate) fn open_child(&self, name: &OsStr) -> Result<Self, String> {
        if name.is_empty() || name == "." || name == ".." || name.as_bytes().contains(&b'/') {
            return Err("invalid child directory name".to_owned());
        }
        let child_fd = match openat_dir_nofollow(self.fd.as_raw_fd(), name) {
            Ok(fd) => fd,
            Err(err)
                if err.raw_os_error() == Some(libc::ELOOP)
                    || (err.raw_os_error() == Some(libc::ENOTDIR)
                        && is_symlink_at(self.fd.as_raw_fd(), name)) =>
            {
                return Err("worktree root is a symlink".to_owned());
            }
            Err(err) => return Err(err.to_string()),
        };
        let canon_path = fd_real_path(child_fd.as_raw_fd()).map_err(|e| e.to_string())?;
        let expected = self.canon_path.join(name);
        if canon_path != expected {
            return Err("worktree root path does not match pinned parent".to_owned());
        }
        let st = fstat_fd(child_fd.as_raw_fd()).map_err(|e| e.to_string())?;
        let id = DirIdentity { dev: st.st_dev, ino: st.st_ino };
        let perm = DirPerm::from_stat(&st);
        let parent_fd = dup_fd_cloexec(self.fd.as_raw_fd()).ok();
        let mut ancestor_perms = self.ancestor_perms.clone();
        ancestor_perms.push(Some(self.perm));
        Ok(Self { fd: child_fd, parent_fd, canon_path, id, perm, ancestor_perms })
    }
}

/// Snapshot the `(st_dev, st_ino)` of every existing Git worktree admin
/// directory under `<src_common_git>/worktrees/` BEFORE `git worktree add` runs
/// so any pre-existing sibling worktree moved into the destination path via
/// `git worktree move` is unambiguously distinguished from the newly created
/// worktree registration.
pub(crate) fn snapshot_git_worktree_dirs(src: &PinnedDir) -> Option<HashSet<DirIdentity>> {
    let common_fd = open_git_common_dir_fd(src.fd.as_raw_fd(), &src.canon_path)?;
    let mut set = HashSet::new();
    let Ok(worktrees_fd) = openat_dir_nofollow(common_fd.as_raw_fd(), OsStr::new("worktrees"))
    else {
        return Some(set);
    };
    let entries = sorted_dir_entries_fd(worktrees_fd.as_raw_fd()).ok()?;
    for (name, kind) in entries {
        if kind != DirEntryKind::Dir {
            continue;
        }
        if let Ok(entry_fd) = openat_dir_nofollow(worktrees_fd.as_raw_fd(), &name)
            && let Ok(st) = fstat_fd(entry_fd.as_raw_fd())
        {
            set.insert(DirIdentity { dev: st.st_dev, ino: st.st_ino });
        }
    }
    Some(set)
}

/// Resolve the canonical path of an already-opened directory FD directly from
/// the kernel (`F_GETPATH` on macOS, `/proc/self/fd` on Linux) without ever
/// reopening a pathname.
fn fd_real_path(fd: RawFd) -> io::Result<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let mut buf = vec![0u8; libc::PATH_MAX as usize];
        let rc = unsafe { libc::fcntl(fd, libc::F_GETPATH, buf.as_mut_ptr()) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        Ok(PathBuf::from(OsStr::from_bytes(&buf[..len])))
    }
    #[cfg(not(target_os = "macos"))]
    {
        fs::read_link(format!("/proc/self/fd/{fd}"))
    }
}

/// Normalize an absolute path lexically (rejecting `..`) and map macOS's
/// fixed system root symlinks (`/var`, `/tmp`, `/etc` → `/private/...`) so
/// component-wise `O_NOFOLLOW` traversal accepts standard macOS paths while
/// still rejecting any user/ancestor symlink.
fn normalize_pin_path(path: &Path) -> Result<(PathBuf, Vec<OsString>), String> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map_err(|e| e.to_string())?.join(path)
    };
    let mut comps: Vec<OsString> = Vec::new();
    for c in abs.components() {
        match c {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(s) => comps.push(s.to_os_string()),
            Component::ParentDir => return Err("path contains '..'".to_owned()),
            Component::Prefix(_) => return Err("unsupported path prefix".to_owned()),
        }
    }
    #[cfg(target_os = "macos")]
    if let Some(first) = comps.first()
        && (first == "var" || first == "tmp" || first == "etc")
    {
        comps.insert(0, OsString::from("private"));
    }
    let mut normalized = PathBuf::from("/");
    for c in &comps {
        normalized.push(c);
    }
    Ok((normalized, comps))
}

/// Lexically resolve `target` relative to `base` (handling `..` without touching
/// the filesystem), used for reading Git `commondir` and JJ `.jj/repo` pointers.
fn resolve_relative_clean(base: &Path, target: &Path) -> Option<PathBuf> {
    let mut stack: Vec<OsString> = Vec::new();
    let iter = if target.is_absolute() {
        target.components().collect::<Vec<_>>()
    } else {
        base.components().chain(target.components()).collect::<Vec<_>>()
    };
    for c in iter {
        match c {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(s) => stack.push(s.to_os_string()),
            Component::ParentDir => {
                stack.pop()?;
            }
            Component::Prefix(_) => return None,
        }
    }
    let mut out = PathBuf::from("/");
    for s in stack {
        out.push(s);
    }
    Some(out)
}

/// Open a directory component-by-component with `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`
/// from the highest readable ancestor (normally `/`), refusing any symlinked
/// ancestor or leaf, and verifying that the opened FD's kernel real path
/// (`F_GETPATH` / `/proc/self/fd`) matches the normalized input path so an
/// ancestor swap above a sandbox or execute-only boundary cannot redirect it.
pub(crate) fn open_pinned_dir(path: &Path) -> Result<PinnedDir, String> {
    let (expected_path, comps) = normalize_pin_path(path)?;
    // Collect `(mode, gid)` for every ancestor directory strictly above the
    // target leaf (`/` plus `comps[0..comps.len() - 1]`).
    let mut ancestor_perms: Vec<Option<DirPerm>> = Vec::with_capacity(comps.len());
    let lstat_dir_perm = |p: &Path| -> Option<DirPerm> {
        fs::symlink_metadata(p).ok().map(|m| DirPerm::from_meta(&m))
    };

    let mut cur_fd: Option<OwnedFd> = {
        let raw_fd = unsafe {
            libc::open(c"/".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC)
        };
        if raw_fd >= 0 {
            let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
            if !comps.is_empty() {
                ancestor_perms
                    .push(fstat_fd(fd.as_raw_fd()).ok().map(|st| DirPerm::from_stat(&st)));
            }
            Some(fd)
        } else {
            let err = io::Error::last_os_error();
            if !matches!(err.raw_os_error(), Some(libc::EPERM | libc::EACCES)) || comps.is_empty() {
                return Err(err.to_string());
            }
            if !comps.is_empty() {
                ancestor_perms.push(lstat_dir_perm(Path::new("/")));
            }
            None
        }
    };
    let mut prev_fd: Option<OwnedFd> = None;

    for (idx, comp) in comps.iter().enumerate() {
        let is_last = idx + 1 == comps.len();
        if let Some(parent_fd) = cur_fd.take() {
            match openat_dir_nofollow(parent_fd.as_raw_fd(), comp) {
                Ok(next_fd) => {
                    if !is_last {
                        ancestor_perms.push(
                            fstat_fd(next_fd.as_raw_fd()).ok().map(|st| DirPerm::from_stat(&st)),
                        );
                    }
                    prev_fd = Some(parent_fd);
                    cur_fd = Some(next_fd);
                }
                Err(err)
                    if err.raw_os_error() == Some(libc::ELOOP)
                        || (err.raw_os_error() == Some(libc::ENOTDIR)
                            && is_symlink_at(parent_fd.as_raw_fd(), comp)) =>
                {
                    return Err(if is_last {
                        "worktree root is a symlink".to_owned()
                    } else {
                        "worktree ancestor is a symlink".to_owned()
                    });
                }
                Err(err)
                    if matches!(err.raw_os_error(), Some(libc::EPERM | libc::EACCES))
                        && !is_last =>
                {
                    // Unreadable ancestor (e.g. `0111` execute-only dir or sandbox
                    // boundary): drop handle and step to the next deeper prefix;
                    // `fd_real_path == expected_path` below still rejects any
                    // symlink above the re-anchored prefix.
                    let mut prefix = PathBuf::from("/");
                    for c in &comps[..=idx] {
                        prefix.push(c);
                    }
                    ancestor_perms.push(lstat_dir_perm(&prefix));
                    prev_fd = None;
                    cur_fd = None;
                }
                Err(err) => return Err(err.to_string()),
            }
        } else {
            let mut prefix = PathBuf::from("/");
            for c in &comps[..=idx] {
                prefix.push(c);
            }
            let cprefix = CString::new(prefix.as_os_str().as_bytes())
                .map_err(|_| "path contains NUL byte".to_owned())?;
            let raw_fd = unsafe {
                libc::open(
                    cprefix.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if raw_fd >= 0 {
                let next_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
                if !is_last {
                    ancestor_perms
                        .push(fstat_fd(next_fd.as_raw_fd()).ok().map(|st| DirPerm::from_stat(&st)));
                }
                prev_fd = None;
                cur_fd = Some(next_fd);
            } else {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::ELOOP)
                    || (err.raw_os_error() == Some(libc::ENOTDIR)
                        && fs::symlink_metadata(&prefix).is_ok_and(|m| m.file_type().is_symlink()))
                {
                    return Err(if is_last {
                        "worktree root is a symlink".to_owned()
                    } else {
                        "worktree ancestor is a symlink".to_owned()
                    });
                }
                if matches!(err.raw_os_error(), Some(libc::EPERM | libc::EACCES)) && !is_last {
                    ancestor_perms.push(lstat_dir_perm(&prefix));
                    continue;
                }
                return Err(err.to_string());
            }
        }
    }

    let cur_fd = cur_fd.ok_or_else(|| "could not open directory".to_owned())?;
    let canon_path = fd_real_path(cur_fd.as_raw_fd()).map_err(|e| e.to_string())?;
    if canon_path != expected_path {
        return Err("worktree ancestor is a symlink".to_owned());
    }
    let st = fstat_fd(cur_fd.as_raw_fd()).map_err(|e| e.to_string())?;
    let id = DirIdentity { dev: st.st_dev, ino: st.st_ino };
    let perm = DirPerm::from_stat(&st);
    let parent_fd = if prev_fd.is_some() {
        prev_fd
    } else if canon_path == Path::new("/") {
        None
    } else {
        openat_dir_nofollow(cur_fd.as_raw_fd(), OsStr::new("..")).ok()
    };
    Ok(PinnedDir { fd: cur_fd, parent_fd, canon_path, id, perm, ancestor_perms })
}

/// Open the Git common directory anchored to `root_fd` (handles both main
/// `.git/` directories and linked-worktree `.git` files via `gitdir:`/`commondir`).
fn open_git_common_dir_fd(root_fd: RawFd, root_canon: &Path) -> Option<OwnedFd> {
    if let Ok(git_fd) = openat_dir_nofollow(root_fd, OsStr::new(".git")) {
        return Some(git_fd);
    }
    let git_file_fd = openat_file_nofollow(root_fd, OsStr::new(".git")).ok()?;
    let git_file = File::from(git_file_fd);
    if !git_file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    git_file.take(4096).read_to_string(&mut text).ok()?;
    let raw_gitdir = text.lines().next()?.strip_prefix("gitdir:")?.trim();
    if raw_gitdir.is_empty() {
        return None;
    }
    let gitdir_path = resolve_relative_clean(root_canon, Path::new(raw_gitdir))?;
    let gitdir_pinned = open_pinned_dir(&gitdir_path).ok()?;
    if let Ok(common_fd) =
        openat_file_nofollow(gitdir_pinned.fd.as_raw_fd(), OsStr::new("commondir"))
    {
        let common_file = File::from(common_fd);
        if common_file.metadata().ok()?.is_file() {
            let mut common_text = String::new();
            common_file.take(4096).read_to_string(&mut common_text).ok()?;
            let rel = common_text.trim();
            if !rel.is_empty() {
                let common_path =
                    resolve_relative_clean(&gitdir_pinned.canon_path, Path::new(rel))?;
                return Some(open_pinned_dir(&common_path).ok()?.fd);
            }
        }
    }
    Some(gitdir_pinned.fd)
}

/// Resolve the Git common directory identity (`st_dev`, `st_ino`) anchored to
/// `root_fd`.
fn git_common_dir_id(root_fd: RawFd, root_canon: &Path) -> Option<DirIdentity> {
    let fd = open_git_common_dir_fd(root_fd, root_canon)?;
    let st = fstat_fd(fd.as_raw_fd()).ok()?;
    Some(DirIdentity { dev: st.st_dev, ino: st.st_ino })
}

/// Resolve the Jujutsu repository store identity (`st_dev`, `st_ino`) anchored
/// to `root_fd` (handles both primary `.jj/repo/` directories and secondary
/// workspace `.jj/repo` pointer files).
fn jj_repo_store_id(root_fd: RawFd, root_canon: &Path) -> Option<DirIdentity> {
    let jj_fd = openat_dir_nofollow(root_fd, OsStr::new(".jj")).ok()?;
    if let Ok(repo_fd) = openat_dir_nofollow(jj_fd.as_raw_fd(), OsStr::new("repo")) {
        let st = fstat_fd(repo_fd.as_raw_fd()).ok()?;
        return Some(DirIdentity { dev: st.st_dev, ino: st.st_ino });
    }
    let repo_file_fd = openat_file_nofollow(jj_fd.as_raw_fd(), OsStr::new("repo")).ok()?;
    let repo_file = File::from(repo_file_fd);
    if !repo_file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    repo_file.take(4096).read_to_string(&mut text).ok()?;
    let target = text.trim();
    if target.is_empty() {
        return None;
    }
    let store_path = resolve_relative_clean(&root_canon.join(".jj"), Path::new(target))?;
    Some(open_pinned_dir(&store_path).ok()?.id)
}

/// Resolve a linked Git worktree's common-dir identity AND verify that the
/// worktree's trusted `<gitdir>/gitdir` back-pointer inside the repository's
/// `.git/worktrees/<admin>` directory points back to `dst.canon_path/.git`
/// (refusing any substituted sibling worktree of the same repository).
fn verify_git_worktree_identity(
    src: &PinnedDir,
    dst: &PinnedDir,
    git: &Tool,
    expected: &ExpectedWorktreeIdentity<'_>,
) -> Result<(), String> {
    if let Some(expected_name) = expected.workspace_name
        && dst.canon_path.file_name() != Some(OsStr::new(expected_name))
    {
        return Err("destination worktree name does not match created worktree".to_owned());
    }
    let src_common = git_common_dir_id(src.fd.as_raw_fd(), &src.canon_path)
        .ok_or_else(|| "could not resolve source git common directory".to_owned())?;

    // Destination MUST be a linked worktree (`.git` regular file), not a
    // standalone repository.
    let git_file_fd = openat_file_nofollow(dst.fd.as_raw_fd(), OsStr::new(".git"))
        .map_err(|_| "destination worktree does not belong to source repository".to_owned())?;
    let git_file = File::from(git_file_fd);
    if !git_file.metadata().is_ok_and(|m| m.is_file()) {
        return Err("destination worktree does not belong to source repository".to_owned());
    }
    let mut text = String::new();
    git_file
        .take(4096)
        .read_to_string(&mut text)
        .map_err(|e| format!("could not read destination .git pointer: {e}"))?;
    let raw_gitdir = text
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("gitdir:"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "invalid destination .git pointer".to_owned())?;
    let gitdir_path = resolve_relative_clean(&dst.canon_path, Path::new(raw_gitdir))
        .ok_or_else(|| "invalid destination gitdir path".to_owned())?;
    let gitdir_pinned = open_pinned_dir(&gitdir_path)
        .map_err(|_| "destination worktree does not belong to source repository".to_owned())?;

    // 1. Common repository identity must match `src`.
    let dst_common = {
        let common_fd = openat_file_nofollow(gitdir_pinned.fd.as_raw_fd(), OsStr::new("commondir"))
            .map_err(|_| "destination worktree does not belong to source repository".to_owned())?;
        let common_file = File::from(common_fd);
        if !common_file.metadata().is_ok_and(|m| m.is_file()) {
            return Err("destination worktree does not belong to source repository".to_owned());
        }
        let mut common_text = String::new();
        common_file
            .take(4096)
            .read_to_string(&mut common_text)
            .map_err(|_| "destination worktree does not belong to source repository".to_owned())?;
        let rel = common_text.trim();
        let common_path = resolve_relative_clean(&gitdir_pinned.canon_path, Path::new(rel))
            .ok_or_else(|| {
                "destination worktree does not belong to source repository".to_owned()
            })?;
        open_pinned_dir(&common_path)
            .map_err(|_| "destination worktree does not belong to source repository".to_owned())?
            .id
    };
    if dst_common != src_common {
        return Err("destination worktree does not belong to source repository".to_owned());
    }

    // 1b. If we snapshotted `.git/worktrees/*` before creation, refuse any
    //     pre-existing worktree registration (catches a sibling worktree moved
    //     into the destination path via `git worktree move`, which updates its
    //     back-pointer).
    if let Some(pre_existing) = expected.pre_existing_gitdirs
        && pre_existing.contains(&gitdir_pinned.id)
    {
        return Err(
            "destination worktree uses a pre-existing git registration (possible sibling substitution)"
                .to_owned(),
        );
    }

    // 2. Per-worktree back-pointer inside the trusted repository admin dir
    //    (`<common>/worktrees/<admin>/gitdir`) must point back to this exact
    //    `dst.canon_path/.git` (rejects a substituted sibling worktree of the
    //    same repository).
    let back_fd = openat_file_nofollow(gitdir_pinned.fd.as_raw_fd(), OsStr::new("gitdir"))
        .map_err(|_| "destination worktree identity back-pointer is missing".to_owned())?;
    let back_file = File::from(back_fd);
    if !back_file.metadata().is_ok_and(|m| m.is_file()) {
        return Err("destination worktree identity back-pointer is not a regular file".to_owned());
    }
    let mut back_text = String::new();
    back_file
        .take(4096)
        .read_to_string(&mut back_text)
        .map_err(|_| "could not read destination worktree back-pointer".to_owned())?;
    let back_raw = back_text.trim();
    let (back_norm, _) = normalize_pin_path(Path::new(back_raw))
        .map_err(|_| "invalid destination worktree back-pointer".to_owned())?;
    if back_norm != dst.canon_path.join(".git") {
        return Err(
            "destination worktree identity does not match expected checkout (possible sibling substitution)"
                .to_owned(),
        );
    }

    // 3. When checking out a verified PR OID, confirm the pinned destination FD
    //    actually sits on that exact commit.
    if let Some(expected_oid) = expected.head_oid {
        let (code, stdout, stderr) = git
            .output_raw_in_dir_fd(
                &["rev-parse", "--verify", "HEAD^{commit}"],
                dst.fd.as_raw_fd(),
                &[],
                None,
            )
            .map_err(|e| format!("could not verify destination HEAD: {e}"))?;
        if code != 0 {
            return Err(format!("could not verify destination HEAD: {}", stderr.trim()));
        }
        let actual_oid = String::from_utf8_lossy(&stdout).trim().to_owned();
        if actual_oid != expected_oid {
            return Err(format!(
                "destination worktree HEAD ({actual_oid}) does not match expected commit ({expected_oid})"
            ));
        }
    }
    Ok(())
}

/// Ask Jujutsu for the workspace name recorded in the pinned workspace `dir_fd`
/// without snapshotting (`--ignore-working-copy`).
fn jj_workspace_name_fd(jj: &Tool, dir_fd: RawFd) -> Result<String, String> {
    let args = [
        "--no-pager",
        "--color=never",
        "workspace",
        "list",
        "--ignore-working-copy",
        "-T",
        "if(target.current_working_copy(), name)",
    ];
    let (code, stdout, stderr) =
        jj.output_raw_in_dir_fd(&args, dir_fd, &[], None).map_err(|e| e.0)?;
    if code != 0 {
        let detail = stderr.trim();
        return Err(if detail.is_empty() {
            format!("jj workspace list failed (exit {code})")
        } else {
            detail.to_owned()
        });
    }
    let name = String::from_utf8(stdout)
        .map_err(|_| "jj workspace name was not valid UTF-8".to_owned())?
        .trim()
        .to_owned();
    if name.is_empty() {
        return Err("could not determine jj workspace name".to_owned());
    }
    Ok(name)
}

/// Verify that a pinned Jujutsu destination workspace belongs to `src`'s exact
/// repository store AND carries the specific expected workspace identity
/// (refusing any substituted sibling workspace of the same repository).
fn verify_jj_workspace_identity(
    src: &PinnedDir,
    dst: &PinnedDir,
    jj: &Tool,
    expected: &ExpectedWorktreeIdentity<'_>,
) -> Result<(), String> {
    let jj_fd = openat_dir_nofollow(dst.fd.as_raw_fd(), OsStr::new(".jj"))
        .map_err(|_| "destination workspace does not belong to source repository".to_owned())?;
    let repo_ptr_fd = openat_file_nofollow(jj_fd.as_raw_fd(), OsStr::new("repo"))
        .map_err(|_| "destination workspace does not belong to source repository".to_owned())?;
    if !File::from(repo_ptr_fd).metadata().is_ok_and(|m| m.is_file()) {
        return Err("destination workspace does not belong to source repository".to_owned());
    }

    let src_store = jj_repo_store_id(src.fd.as_raw_fd(), &src.canon_path);
    let dst_store = jj_repo_store_id(dst.fd.as_raw_fd(), &dst.canon_path);
    if src_store.is_none() || src_store != dst_store {
        return Err("destination workspace does not belong to source repository".to_owned());
    }

    let dst_ws_name = jj_workspace_name_fd(jj, dst.fd.as_raw_fd())
        .map_err(|e| format!("could not verify destination jj workspace identity: {e}"))?;
    if let Some(expected_name) = expected.workspace_name {
        if dst_ws_name != expected_name {
            return Err(format!(
                "destination workspace identity '{dst_ws_name}' does not match expected workspace '{expected_name}'"
            ));
        }
    } else {
        let src_ws_name = jj_workspace_name_fd(jj, src.fd.as_raw_fd())
            .map_err(|e| format!("could not verify source jj workspace identity: {e}"))?;
        if dst_ws_name == src_ws_name {
            return Err(
                "destination workspace has the same identity as source workspace".to_owned()
            );
        }
    }
    Ok(())
}

/// Confirm that the pinned destination checkout belongs to the same Git or
/// Jujutsu repository as the pinned source checkout AND matches the specific
/// worktree/workspace identity (refusing unrelated directories and substituted
/// sibling worktrees sharing the same repository store).
fn verify_worktree_belongs_to_source(
    src: &PinnedDir,
    dst: &PinnedDir,
    vcs_type: VcsType,
    vcs_tool: &Tool,
    expected: &ExpectedWorktreeIdentity<'_>,
) -> Result<(), String> {
    if let Some(expected_id) = expected.expected_dir_id
        && dst.id != expected_id
    {
        return Err(
            "destination worktree inode does not match pre-reserved directory (possible sibling substitution)"
                .to_owned(),
        );
    }
    match vcs_type {
        VcsType::Git => verify_git_worktree_identity(src, dst, vcs_tool, expected),
        VcsType::Jj => verify_jj_workspace_identity(src, dst, vcs_tool, expected),
    }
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
/// relative path inside `src_canon`, its `fstat` metadata, whether any symlink
/// was traversed, and the `(mode, gid)` of every traversed source parent
/// directory.
fn open_contained_source_file(
    src_root_fd: RawFd,
    src_canon: &Path,
    rel: &Path,
) -> Result<(File, PathBuf, fs::Metadata, bool, Vec<DirPerm>), String> {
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
                    let mut parents_perms = Vec::with_capacity(dir_stack.len());
                    for (part, dir_fd) in &dir_stack {
                        resolved_rel.push(part);
                        let dir_st = fstat_fd(dir_fd.as_raw_fd()).map_err(|e| e.to_string())?;
                        parents_perms.push(DirPerm::from_stat(&dir_st));
                    }
                    resolved_rel.push(&comp);
                    return Ok((file, resolved_rel, meta, followed_symlink, parents_perms));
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
/// using `mkdirat` (starting at `0700`, attempting to match group ownership
/// when needed, then `fchmod` to preserve restrictive source permissions) and
/// `openat(..., O_DIRECTORY | O_NOFOLLOW)`. Refuses when pre-existing
/// destination parent permissions or group ownership would broaden non-owner
/// traversal compared to the source directory chain.
#[allow(clippy::too_many_arguments)]
fn open_or_create_dest_parent(
    dst_root_fd: RawFd,
    dst_ancestors: &[Option<DirPerm>],
    dst_root_perm: DirPerm,
    src_root_fd: RawFd,
    src_ancestors: &[Option<DirPerm>],
    src_root_perm: DirPerm,
    rel_parent: &Path,
    src_parents: &[DirPerm],
    src_file_mode: u32,
) -> Result<OwnedFd, String> {
    let mut dst_current: Option<OwnedFd> = None;
    let mut src_current: Option<OwnedFd> = None;
    let mut src_walk_alive = true;
    let src_parents_mask = src_parents.iter().fold(0o777u32, |acc, p| acc & p.mode);
    let euid = unsafe { libc::geteuid() };
    let mut dst_dirs = Vec::with_capacity(dst_ancestors.len() + src_parents.len() + 1);
    for anc in dst_ancestors {
        // Conservatively treat unreadable destination ancestors as fully
        // traversable so we never assume restriction we cannot verify.
        dst_dirs.push(anc.unwrap_or(DirPerm { mode: 0o777, uid: 0, gid: 0 }));
    }
    dst_dirs.push(dst_root_perm);

    for component in rel_parent.components() {
        let Component::Normal(name) = component else {
            return Err("unsafe destination path".to_owned());
        };
        if name == ".git" || name == ".jj" {
            return Err("VCS metadata is never copied".to_owned());
        }
        // Inspect the corresponding source parent directory (when not behind a
        // symlink) so newly created destination directories inherit restrictive
        // permissions and group ownership instead of widening to 0755 or a
        // different group.
        let src_comp_perm = if src_walk_alive {
            let src_parent_fd = src_current.as_ref().map_or(src_root_fd, AsRawFd::as_raw_fd);
            match openat_dir_nofollow(src_parent_fd, name) {
                Ok(fd) => {
                    let perm = fstat_fd(fd.as_raw_fd()).map(|st| DirPerm::from_stat(&st)).ok();
                    src_current = Some(fd);
                    perm
                }
                Err(_) => {
                    src_walk_alive = false;
                    None
                }
            }
        } else {
            None
        };
        let src_comp_mode = src_comp_perm.map_or(src_parents_mask, |p| p.mode);

        let parent_fd = dst_current.as_ref().map_or(dst_root_fd, AsRawFd::as_raw_fd);
        let cname = cstring_os(name)?;
        // Always start new directories at 0700 so secrets cannot be exposed
        // during traversal/creation; then set final permissions bounded by both
        // source restrictions and destination root umask.
        let rc = unsafe { libc::mkdirat(parent_fd, cname.as_ptr(), 0o700) };
        let created_here = if rc == 0 {
            true
        } else {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::AlreadyExists {
                return Err(err.to_string());
            }
            false
        };
        let next_fd = match openat_dir_nofollow(parent_fd, name) {
            Ok(next_fd) => next_fd,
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
        };
        let actual_perm = if created_here {
            let mut st = fstat_fd(next_fd.as_raw_fd()).map_err(|e| e.to_string())?;
            if let Some(sp) = src_comp_perm
                && st.st_gid != sp.gid
                && group_bits_affect_access(sp.mode)
            {
                unsafe {
                    libc::fchown(next_fd.as_raw_fd(), (!0u32) as libc::uid_t, sp.gid);
                }
                st = fstat_fd(next_fd.as_raw_fd()).map_err(|e| e.to_string())?;
            }
            // If the source directory granted group-only traversal and the
            // newly created destination directory could not take the same GID,
            // keep it owner-only (0700) rather than granting a different group
            // traversal.
            let target_mode = if let Some(sp) = src_comp_perm
                && st.st_gid != sp.gid
                && (sp.mode & 0o010) != 0
                && (sp.mode & 0o001) == 0
            {
                0o700
            } else {
                ((src_comp_mode & src_root_perm.mode & src_parents_mask & dst_root_perm.mode)
                    & 0o077)
                    | ((src_comp_mode & 0o700) | 0o700)
            };
            let fchmod_rc =
                unsafe { libc::fchmod(next_fd.as_raw_fd(), target_mode as libc::mode_t) };
            if fchmod_rc < 0 {
                return Err(format!(
                    "could not set destination directory permissions: {}",
                    io::Error::last_os_error()
                ));
            }
            DirPerm { mode: target_mode, uid: st.st_uid, gid: st.st_gid }
        } else {
            let st = fstat_fd(next_fd.as_raw_fd()).map_err(|e| e.to_string())?;
            DirPerm::from_stat(&st)
        };
        dst_dirs.push(actual_perm);
        dst_current = Some(next_fd);
    }

    let mut src_full = Vec::with_capacity(src_ancestors.len() + src_parents.len() + 1);
    for anc in src_ancestors {
        // Conservatively treat unreadable source ancestors as owner-only to
        // `euid` so we never broaden access beyond an unverified restriction.
        src_full.push(anc.unwrap_or(DirPerm { mode: 0o700, uid: euid, gid: 0 }));
    }
    let src_root_idx = src_full.len();
    src_full.push(src_root_perm);
    src_full.extend_from_slice(src_parents);

    let dst_root_idx = dst_ancestors.len();
    // Enforce BOTH:
    // 1. Full chain from `/` down (catches copying out of a private `0700`
    //    ancestor above `src_root` into a shared traversable destination), AND
    // 2. Within-checkout chain from checkout root down (catches broadening a
    //    `0700` or group-restricted subdirectory inside the worktree even when
    //    both roots share a `0700` parent such as `$TMPDIR` or a home dir).
    check_dest_traversal_policy(&src_full, src_file_mode, &dst_dirs).map_err(str::to_owned)?;
    check_dest_traversal_policy(
        &src_full[src_root_idx..],
        src_file_mode,
        &dst_dirs[dst_root_idx..],
    )
    .map_err(str::to_owned)?;

    match dst_current {
        Some(fd) => Ok(fd),
        None => dup_fd_cloexec(dst_root_fd).map_err(|e| e.to_string()),
    }
}

/// True if `dir_fd` directly contains a `.git` or `.jj` entry (file or dir).
fn dir_has_vcs_marker(dir_fd: RawFd) -> io::Result<bool> {
    for marker in [c".git", c".jj"] {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let rc =
            unsafe { libc::fstatat(dir_fd, marker.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
        if rc == 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::NotFound && err.raw_os_error() != Some(libc::ENOTDIR) {
            return Err(err);
        }
    }
    Ok(false)
}

/// True if `dir_fd` or any of its ancestor directories up to `/` contains a
/// `.git` or `.jj` marker (meaning a temporary file created there could be seen
/// by an enclosing Git or Jujutsu checkout). Fails closed (`true`) on any
/// unexpected inspection error.
fn is_inside_any_vcs(dir_fd: RawFd) -> bool {
    let Ok(mut cur_fd) = dup_fd_cloexec(dir_fd) else {
        return true;
    };
    loop {
        match dir_has_vcs_marker(cur_fd.as_raw_fd()) {
            Ok(true) | Err(_) => return true,
            Ok(false) => {}
        }
        let Ok(cur_st) = fstat_fd(cur_fd.as_raw_fd()) else {
            return true;
        };
        match openat_dir_nofollow(cur_fd.as_raw_fd(), OsStr::new("..")) {
            Ok(parent_fd) => {
                let Ok(parent_st) = fstat_fd(parent_fd.as_raw_fd()) else {
                    return true;
                };
                if parent_st.st_dev == cur_st.st_dev && parent_st.st_ino == cur_st.st_ino {
                    return false;
                }
                cur_fd = parent_fd;
            }
            Err(err) if matches!(err.raw_os_error(), Some(libc::EACCES | libc::EPERM)) => {
                // Inside a sandbox or execute-only (`0111`) ancestor, `open("..")`
                // may fail while `lstat("<ancestor>/.git")` still succeeds.
                let Ok(cur_canon) = fd_real_path(cur_fd.as_raw_fd()) else {
                    return true;
                };
                for anc in cur_canon.ancestors().skip(1) {
                    for marker in [".git", ".jj"] {
                        match fs::symlink_metadata(anc.join(marker)) {
                            Ok(_) => return true,
                            Err(e)
                                if e.kind() == io::ErrorKind::NotFound
                                    || e.raw_os_error() == Some(libc::ENOTDIR) => {}
                            Err(_) => return true,
                        }
                    }
                }
                return false;
            }
            Err(_) => return true,
        }
    }
}

/// Open `dst`'s own Git admin directory (`.git/` or its `gitdir:` target) if
/// it lives on the same filesystem (`dst_dev`) and inside a `.git` directory
/// (which is unconditionally invisible to both Git and Jujutsu).
fn open_git_admin_dir_same_dev(
    dst_root_fd: RawFd,
    dst_canon: &Path,
    dst_dev: libc::dev_t,
) -> Option<OwnedFd> {
    if let Ok(git_fd) = openat_dir_nofollow(dst_root_fd, OsStr::new(".git"))
        && fstat_fd(git_fd.as_raw_fd()).is_ok_and(|st| st.st_dev == dst_dev)
    {
        return Some(git_fd);
    }
    let git_file_fd = openat_file_nofollow(dst_root_fd, OsStr::new(".git")).ok()?;
    let git_file = File::from(git_file_fd);
    if !git_file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    git_file.take(4096).read_to_string(&mut text).ok()?;
    let raw_gitdir = text.lines().next()?.strip_prefix("gitdir:")?.trim();
    if raw_gitdir.is_empty() {
        return None;
    }
    let gitdir_path = resolve_relative_clean(dst_canon, Path::new(raw_gitdir))?;
    let pinned = open_pinned_dir(&gitdir_path).ok()?;
    if pinned.id.dev != dst_dev {
        return None;
    }
    if !pinned.canon_path.components().any(|c| matches!(c, Component::Normal(s) if s == ".git")) {
        return None;
    }
    Some(pinned.fd)
}

/// Private `0700` staging directory created in a same-filesystem location that
/// is excluded from EVERY Git and Jujutsu working copy (neither inside `dst`
/// nor inside any enclosing repository), so neither a concurrent VCS snapshot
/// nor a sudden crash can ever expose an in-flight secret. Removed on drop.
struct StagingDir {
    parent_fd: OwnedFd,
    name: CString,
    fd: OwnedFd,
}

impl StagingDir {
    fn create_in_owned(parent_fd: OwnedFd) -> Result<Self, String> {
        let pid = std::process::id();
        let ts = crate::time::now_ms();
        let euid = unsafe { libc::geteuid() };
        for attempt in 0u32..64 {
            let raw_name = format!(".tempest-inc-stage-{pid}-{ts}-{attempt}");
            let cname = CString::new(raw_name.as_str()).expect("ascii staging dir name");
            let rc = unsafe { libc::mkdirat(parent_fd.as_raw_fd(), cname.as_ptr(), 0o700) };
            if rc == 0 {
                let fd = openat_dir_nofollow(parent_fd.as_raw_fd(), OsStr::new(&raw_name))
                    .map_err(|e| format!("could not open staging directory: {e}"))?;
                let st = fstat_fd(fd.as_raw_fd()).map_err(|e| e.to_string())?;
                if st.st_uid != euid || (st.st_mode as u32 & 0o077) != 0 {
                    unsafe {
                        libc::unlinkat(parent_fd.as_raw_fd(), cname.as_ptr(), libc::AT_REMOVEDIR);
                    }
                    return Err("staging directory permissions were not private".to_owned());
                }
                return Ok(Self { parent_fd, name: cname, fd });
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::AlreadyExists {
                return Err(format!("could not create staging directory: {err}"));
            }
        }
        Err("could not allocate unique staging directory".to_owned())
    }

    /// Pick a same-filesystem staging location invisible to BOTH `dst` and any
    /// enclosing Git or Jujutsu checkout:
    /// 1. `dst_parent_fd` when on `dst_dev` and outside every VCS checkout.
    /// 2. `temp_dirs` (normally `std::env::temp_dir()`) when on `dst_dev` and
    ///    outside every VCS checkout.
    /// 3. `dst`'s own Git admin directory (`.git/` or `gitdir:`) when on
    ///    `dst_dev` (unconditionally ignored by both Git and Jujutsu).
    /// 4. Otherwise fail closed so an in-flight secret is never placed inside
    ///    any working tree.
    fn create_for_dest(
        dst_root_fd: RawFd,
        dst_canon: &Path,
        dst_parent_fd: Option<RawFd>,
        dst_dev: libc::dev_t,
        temp_dirs: &[PathBuf],
    ) -> Result<Self, String> {
        if let Some(pfd) = dst_parent_fd
            && fstat_fd(pfd).is_ok_and(|st| st.st_dev == dst_dev)
            && !is_inside_any_vcs(pfd)
            && let Ok(owned) = dup_fd_cloexec(pfd)
            && let Ok(dir) = Self::create_in_owned(owned)
        {
            return Ok(dir);
        }
        for tmp_path in temp_dirs {
            if let Ok(pinned) = open_pinned_dir(tmp_path)
                && pinned.id.dev == dst_dev
                && !is_inside_any_vcs(pinned.fd.as_raw_fd())
                && let Ok(dir) = Self::create_in_owned(pinned.fd)
            {
                return Ok(dir);
            }
        }
        if let Some(git_admin_fd) = open_git_admin_dir_same_dev(dst_root_fd, dst_canon, dst_dev)
            && let Ok(dir) = Self::create_in_owned(git_admin_fd)
        {
            return Ok(dir);
        }
        Err("no VCS-invisible same-filesystem staging directory available".to_owned())
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        unsafe {
            libc::unlinkat(self.parent_fd.as_raw_fd(), self.name.as_ptr(), libc::AT_REMOVEDIR);
        }
    }
}

/// Create a private staging file strictly inside `stage_dir_fd` with restrictive
/// mode `0600` and `O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC`.
fn create_staging_file_at(stage_dir_fd: RawFd, seq: &mut u64) -> io::Result<(File, CString)> {
    let pid = std::process::id();
    for _ in 0..64 {
        let n = *seq;
        *seq = seq.wrapping_add(1);
        let name = CString::new(format!("f-{pid}-{n}.tmp")).expect("ascii temp name");
        let fd = unsafe {
            libc::openat(
                stage_dir_fd,
                name.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if fd >= 0 {
            return Ok((unsafe { File::from_raw_fd(fd) }, name));
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::AlreadyExists {
            return Err(err);
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "could not allocate staging file"))
}

/// Atomically publish `staging_name` from `stage_dir_fd` to `leaf` inside
/// `dst_parent_fd` using `linkat` (fails with `EEXIST` without overwriting if
/// `leaf` exists).
fn link_at_exclusive(
    stage_dir_fd: RawFd,
    staging: &CString,
    dst_parent_fd: RawFd,
    leaf: &CString,
) -> io::Result<()> {
    let rc =
        unsafe { libc::linkat(stage_dir_fd, staging.as_ptr(), dst_parent_fd, leaf.as_ptr(), 0) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

enum StagePublishOutcome {
    Published(u64),
    ExceededLimit,
    AlreadyExists,
    Failed(String),
}

/// Stage `src_file` into `stage_dir_fd` (outside every VCS working copy) with
/// initial mode `0600`, preserve/verify `st_gid` whenever group bits affect
/// access, apply `src_file_perm.mode` via `fchmod`, publish atomically into
/// `dst_parent_fd/leaf` via exclusive `linkat`, and unconditionally unlink the
/// staging entry so neither a competing destination file nor an unignored temp
/// file can ever be left inside any checkout.
fn stage_and_publish_file(
    stage_dir_fd: RawFd,
    dst_parent_fd: RawFd,
    leaf: &CString,
    src_file: File,
    max_bytes: u64,
    src_file_perm: DirPerm,
    seq: &mut u64,
) -> StagePublishOutcome {
    let (mut staging_file, staging_name) = match create_staging_file_at(stage_dir_fd, seq) {
        Ok(pair) => pair,
        Err(error) => return StagePublishOutcome::Failed(error.to_string()),
    };

    let copied = match copy_bounded(src_file, &mut staging_file, max_bytes) {
        Ok(CopyOutcome::Copied(bytes)) => bytes,
        Ok(CopyOutcome::ExceededLimit) => {
            drop(staging_file);
            unlink_at(stage_dir_fd, &staging_name);
            return StagePublishOutcome::ExceededLimit;
        }
        Err(error) => {
            drop(staging_file);
            unlink_at(stage_dir_fd, &staging_name);
            return StagePublishOutcome::Failed(error.to_string());
        }
    };

    if group_bits_affect_access(src_file_perm.mode) {
        let mut st = match fstat_fd(staging_file.as_raw_fd()) {
            Ok(st) => st,
            Err(error) => {
                drop(staging_file);
                unlink_at(stage_dir_fd, &staging_name);
                return StagePublishOutcome::Failed(format!("could not stat staged file: {error}"));
            }
        };
        if st.st_gid != src_file_perm.gid {
            unsafe {
                libc::fchown(staging_file.as_raw_fd(), (!0u32) as libc::uid_t, src_file_perm.gid);
            }
            st = match fstat_fd(staging_file.as_raw_fd()) {
                Ok(st) => st,
                Err(error) => {
                    drop(staging_file);
                    unlink_at(stage_dir_fd, &staging_name);
                    return StagePublishOutcome::Failed(format!(
                        "could not stat staged file: {error}"
                    ));
                }
            };
        }
        if let Err(reason) = check_staged_file_gid(src_file_perm, st.st_gid) {
            drop(staging_file);
            unlink_at(stage_dir_fd, &staging_name);
            return StagePublishOutcome::Failed(reason.to_owned());
        }
    }

    if let Err(error) = fchmod_file(&staging_file, src_file_perm.mode) {
        drop(staging_file);
        unlink_at(stage_dir_fd, &staging_name);
        return StagePublishOutcome::Failed(format!("could not set permissions: {error}"));
    }
    drop(staging_file);

    let publish = link_at_exclusive(stage_dir_fd, &staging_name, dst_parent_fd, leaf);
    unlink_at(stage_dir_fd, &staging_name);
    match publish {
        Ok(()) => StagePublishOutcome::Published(copied),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            StagePublishOutcome::AlreadyExists
        }
        Err(error) => StagePublishOutcome::Failed(error.to_string()),
    }
}

fn unlink_at(parent_fd: RawFd, name: &CString) {
    unsafe {
        libc::unlinkat(parent_fd, name.as_ptr(), 0);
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
    // Open both worktree roots component-wise via `openat(..., O_DIRECTORY | O_NOFOLLOW)`
    // so neither ancestor swaps nor a symlinked root leaf can redirect any
    // subsequent FD-anchored operation or VCS subprocess (`fchdir`).
    let src_pinned = match open_pinned_dir(source_root) {
        Ok(pinned) => pinned,
        Err(reason) => {
            if !reason.contains("symlink") && !source_root.join(WORKTREE_INCLUDE_FILE).exists() {
                return None;
            }
            let mut report = WorktreeIncludeReport::default();
            report.record_skip(
                WORKTREE_INCLUDE_FILE,
                format!("could not open source checkout: {reason}"),
            );
            return Some(report);
        }
    };
    let dst_pinned = match open_pinned_dir(dest_root) {
        Ok(pinned) => pinned,
        Err(reason) => {
            let mut report = WorktreeIncludeReport::default();
            report.record_skip(
                WORKTREE_INCLUDE_FILE,
                format!("could not open destination worktree: {reason}"),
            );
            return Some(report);
        }
    };

    copy_worktree_includes_pinned(
        src_pinned,
        dst_pinned,
        vcs_type,
        vcs_tool,
        limits,
        ExpectedWorktreeIdentity::default(),
    )
}

/// Like [`copy_worktree_includes`], using pre-pinned directory handles acquired
/// directly from worktree creation (preventing ancestor replacement between
/// worktree creation and include copying) and verifying the specific created
/// worktree/workspace identity.
pub(crate) fn copy_worktree_includes_pinned(
    src_pinned: PinnedDir,
    dst_pinned: PinnedDir,
    vcs_type: VcsType,
    vcs_tool: &Tool,
    limits: CopyLimits,
    expected: ExpectedWorktreeIdentity<'_>,
) -> Option<WorktreeIncludeReport> {
    if src_pinned.id == dst_pinned.id || src_pinned.canon_path == dst_pinned.canon_path {
        return None;
    }

    let mut report = WorktreeIncludeReport::default();

    // Open `.worktreeinclude` anchored to `src_pinned.fd` (no pathname TOCTOU).
    let contents = match read_safe_include_file(src_pinned.fd.as_raw_fd(), &src_pinned.canon_path) {
        Ok(Some(contents)) => contents,
        Ok(None) => return None,
        Err(reason) => {
            report.record_skip(WORKTREE_INCLUDE_FILE, reason);
            return Some(report);
        }
    };

    if let Err(reason) =
        verify_worktree_belongs_to_source(&src_pinned, &dst_pinned, vcs_type, vcs_tool, &expected)
    {
        report.record_skip(WORKTREE_INCLUDE_FILE, reason);
        return Some(report);
    }

    let matcher = IncludeMatcher::parse(&src_pinned.canon_path, &contents, &mut report.skipped);
    if !matcher.has_positive_rules {
        return (!report.is_empty()).then_some(report);
    }

    // If the new worktree sits inside an ignored directory of the source
    // checkout (e.g. `.claude/worktrees/…`), prune it from source discovery so
    // it can never be copied into itself.
    let dst_rel_in_src =
        dst_pinned.canon_path.strip_prefix(&src_pinned.canon_path).ok().map(Path::to_path_buf);

    let mut copier = Copier {
        src_canon: &src_pinned.canon_path,
        dst_canon: &dst_pinned.canon_path,
        src_root_fd: src_pinned.fd.as_raw_fd(),
        dst_root_fd: dst_pinned.fd.as_raw_fd(),
        dst_parent_fd: dst_pinned.parent_fd.as_ref().map(AsRawFd::as_raw_fd),
        dst_dev: dst_pinned.id.dev,
        src_ancestors: &src_pinned.ancestor_perms,
        dst_ancestors: &dst_pinned.ancestor_perms,
        src_root_perm: src_pinned.perm,
        dst_root_perm: dst_pinned.perm,
        dst_rel_in_src: dst_rel_in_src.as_deref(),
        matcher: &matcher,
        limits,
        copied_bytes: 0,
        staging_dir: None,
        staging_seq: 0,
        staging_temp_dirs: vec![std::env::temp_dir()],
        report: &mut report,
    };

    match vcs_type {
        VcsType::Git => copier.run_git(vcs_tool),
        VcsType::Jj => copier.run_jj(vcs_tool),
    }

    drop(copier);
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

    let (file, _resolved_rel, _meta, _was_symlink, _parents_mask) =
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
    /// True if `rel` is ignored and untracked in the pinned checkout `root_fd`
    /// (`root_canon` is used only for matching relative `.gitignore` paths in JJ).
    fn is_ignored_in(
        &self,
        root_fd: RawFd,
        root_canon: &Path,
        is_dest: bool,
        rel: &Path,
    ) -> Result<bool, String> {
        match self {
            IgnoreAuthority::Git { git } => git_is_path_ignored_fd(git, root_fd, rel),
            IgnoreAuthority::Jj { src_tracked, dst_tracked, src_base, dst_base } => {
                let tracked = if is_dest { dst_tracked } else { src_tracked };
                if tracked.contains(rel) {
                    return Ok(false);
                }
                let base = if is_dest { dst_base } else { src_base };
                is_gitignored_in_tree_fd(root_fd, root_canon, base, rel, MAX_INCLUDE_FILE_BYTES)
            }
        }
    }
}

struct Copier<'a> {
    src_canon: &'a Path,
    dst_canon: &'a Path,
    src_root_fd: RawFd,
    dst_root_fd: RawFd,
    dst_parent_fd: Option<RawFd>,
    dst_dev: libc::dev_t,
    src_ancestors: &'a [Option<DirPerm>],
    dst_ancestors: &'a [Option<DirPerm>],
    src_root_perm: DirPerm,
    dst_root_perm: DirPerm,
    dst_rel_in_src: Option<&'a Path>,
    matcher: &'a IncludeMatcher,
    limits: CopyLimits,
    copied_bytes: u64,
    staging_dir: Option<StagingDir>,
    staging_seq: u64,
    staging_temp_dirs: Vec<PathBuf>,
    report: &'a mut WorktreeIncludeReport,
}

impl Copier<'_> {
    fn stopped(&self) -> bool {
        self.report.limit_reached.is_some()
    }

    fn is_inside_dest(&self, rel: &Path) -> bool {
        self.dst_rel_in_src.is_some_and(|dst_rel| rel == dst_rel || rel.starts_with(dst_rel))
    }

    fn ensure_staging_dir_fd(&mut self) -> Result<RawFd, String> {
        if let Some(dir) = &self.staging_dir {
            return Ok(dir.fd.as_raw_fd());
        }
        let dir = StagingDir::create_for_dest(
            self.dst_root_fd,
            self.dst_canon,
            self.dst_parent_fd,
            self.dst_dev,
            &self.staging_temp_dirs,
        )?;
        let raw = dir.fd.as_raw_fd();
        self.staging_dir = Some(dir);
        Ok(raw)
    }

    fn flush_git_batch(&mut self, git: &Tool, pending: &mut Vec<PathBuf>) {
        if pending.is_empty() || self.stopped() {
            pending.clear();
            return;
        }
        let batch = std::mem::take(pending);
        let authority = IgnoreAuthority::Git { git };
        match git_check_ignored_batch_fd(git, self.dst_root_fd, &batch) {
            Ok(ignored_set) => {
                for rel in &batch {
                    if self.stopped() {
                        break;
                    }
                    if ignored_set.contains(rel) {
                        self.copy_candidate(rel, &authority, true);
                    } else {
                        self.report.record_skip(
                            rel.to_string_lossy(),
                            "not ignored in destination worktree",
                        );
                    }
                }
            }
            Err(_) => {
                // Fall back to per-path check for this chunk (for example,
                // when one candidate sits behind a destination symlink and
                // caused `git check-ignore` to exit 128 for the batch).
                for rel in &batch {
                    if self.stopped() {
                        break;
                    }
                    self.copy_candidate(rel, &authority, false);
                }
            }
        }
    }

    /// Discover ignored untracked entries in a Git repository via
    /// `git ls-files --others --ignored --exclude-standard --directory -z`
    /// bound directly to `src_root_fd` (`fchdir`), streaming candidates in
    /// bounded batches and stopping immediately once copy caps are reached.
    fn run_git(&mut self, git: &Tool) {
        let args = ["ls-files", "--others", "--ignored", "--exclude-standard", "--directory", "-z"];
        let (code, stdout, stderr) =
            match git.output_raw_in_dir_fd(&args, self.src_root_fd, &[], None) {
                Ok(result) => result,
                Err(error) => {
                    self.report.record_skip(
                        WORKTREE_INCLUDE_FILE,
                        format!("could not list ignored files: {error}"),
                    );
                    return;
                }
            };
        if code != 0 {
            let detail = stderr.trim();
            self.report.record_skip(
                WORKTREE_INCLUDE_FILE,
                if detail.is_empty() {
                    format!("git ls-files failed (exit {code})")
                } else {
                    format!("git ls-files failed: {detail}")
                },
            );
            return;
        }

        // Preserve raw Unix path bytes so non-UTF-8 filenames are not silently dropped.
        let mut entries: Vec<(PathBuf, bool)> = Vec::new();
        for raw in stdout.split(|byte| *byte == 0) {
            if raw.is_empty() {
                continue;
            }
            let is_dir = raw.ends_with(b"/");
            let mut trimmed = raw;
            while trimmed.ends_with(b"/") {
                trimmed = &trimmed[..trimmed.len() - 1];
            }
            if trimmed.is_empty() {
                continue;
            }
            entries.push((PathBuf::from(OsStr::from_bytes(trimmed)), is_dir));
        }
        entries.sort();
        entries.dedup();

        // Stream matched candidates in bounded chunks of `GIT_CHECK_IGNORE_CHUNK`
        // so hitting the file/byte cap stops directory walking immediately.
        let mut pending: Vec<PathBuf> = Vec::with_capacity(GIT_CHECK_IGNORE_CHUNK);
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
                    self.stream_ignored_dir_git(&rel, git, &mut pending);
                }
            } else if self.matcher.is_file_included(&rel) {
                pending.push(rel);
                if pending.len() >= GIT_CHECK_IGNORE_CHUNK {
                    self.flush_git_batch(git, &mut pending);
                }
            }
        }
        self.flush_git_batch(git, &mut pending);
    }

    /// Open a relative subdirectory strictly inside `self.src_root_fd`
    /// component-by-component with `O_DIRECTORY | O_NOFOLLOW` (never following
    /// symlinks or escaping `src_root_fd`).
    fn open_src_subdir_nofollow(&self, rel_dir: &Path) -> Option<OwnedFd> {
        let mut cur: Option<OwnedFd> = None;
        for comp in rel_dir.components() {
            let Component::Normal(name) = comp else {
                return None;
            };
            if name == ".git" || name == ".jj" {
                return None;
            }
            let parent_fd = cur.as_ref().map_or(self.src_root_fd, AsRawFd::as_raw_fd);
            cur = Some(openat_dir_nofollow(parent_fd, name).ok()?);
        }
        cur.or_else(|| dup_fd_cloexec(self.src_root_fd).ok())
    }

    fn stream_ignored_dir_git(&mut self, root_rel: &Path, git: &Tool, pending: &mut Vec<PathBuf>) {
        let Some(root_fd) = self.open_src_subdir_nofollow(root_rel) else {
            return;
        };
        let mut stack: Vec<(OwnedFd, PathBuf)> = vec![(root_fd, root_rel.to_path_buf())];
        while let Some((dir_fd, rel_dir)) = stack.pop() {
            if self.stopped() {
                break;
            }
            if self.is_inside_dest(&rel_dir) {
                continue;
            }
            let Ok(entries) = sorted_dir_entries_fd(dir_fd.as_raw_fd()) else {
                continue;
            };
            let mut subdirs = Vec::new();
            for (name, kind) in entries {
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
                if kind == DirEntryKind::Dir {
                    if self.matcher.could_match_inside(&rel)
                        && let Ok(child_fd) = openat_dir_nofollow(dir_fd.as_raw_fd(), &name)
                    {
                        subdirs.push((child_fd, rel));
                    }
                } else if self.matcher.is_file_included(&rel) {
                    pending.push(rel);
                    if pending.len() >= GIT_CHECK_IGNORE_CHUNK {
                        self.flush_git_batch(git, pending);
                    }
                }
            }
            for sub in subdirs.into_iter().rev() {
                stack.push(sub);
            }
        }
    }

    /// Discover ignored untracked files in a Jujutsu repository (colocated or
    /// non-colocated) by reading tracked files from `jj file list` bound to the
    /// pinned directory FDs (failing closed on error) and walking strictly via
    /// the held FDs and `.gitignore` rules read from those same FDs.
    fn run_jj(&mut self, jj: &Tool) {
        let src_tracked = match jj_tracked_files_fd(jj, self.src_root_fd) {
            Ok(tracked) => tracked,
            Err(error) => {
                self.report.record_skip(
                    WORKTREE_INCLUDE_FILE,
                    format!("could not list tracked jj files in source: {error}"),
                );
                return;
            }
        };
        let dst_tracked = match jj_tracked_files_fd(jj, self.dst_root_fd) {
            Ok(tracked) => tracked,
            Err(error) => {
                self.report.record_skip(
                    WORKTREE_INCLUDE_FILE,
                    format!("could not list tracked jj files in destination: {error}"),
                );
                return;
            }
        };
        let tracked_dirs: HashSet<PathBuf> = src_tracked
            .iter()
            .flat_map(|path| path.ancestors().skip(1).map(Path::to_path_buf))
            .filter(|dir| !dir.as_os_str().is_empty())
            .collect();

        let src_base =
            match base_gitignores_fd(self.src_root_fd, self.src_canon, MAX_INCLUDE_FILE_BYTES) {
                Ok(base) => base,
                Err(error) => {
                    self.report.record_skip(
                        WORKTREE_INCLUDE_FILE,
                        format!("could not read source ignore policy: {error}"),
                    );
                    return;
                }
            };
        let dst_base =
            match base_gitignores_fd(self.dst_root_fd, self.dst_canon, MAX_INCLUDE_FILE_BYTES) {
                Ok(base) => base,
                Err(error) => {
                    self.report.record_skip(
                        WORKTREE_INCLUDE_FILE,
                        format!("could not read destination ignore policy: {error}"),
                    );
                    return;
                }
            };
        let mut ignore_stack = src_base.clone();
        let authority = IgnoreAuthority::Jj { src_tracked, dst_tracked, src_base, dst_base };

        self.walk_jj_dir(
            self.src_root_fd,
            Path::new(""),
            false,
            &tracked_dirs,
            &mut ignore_stack,
            &authority,
        );
    }

    fn walk_jj_dir(
        &mut self,
        dir_fd: RawFd,
        rel_dir: &Path,
        parent_ignored: bool,
        tracked_dirs: &HashSet<PathBuf>,
        ignore_stack: &mut Vec<Gitignore>,
        authority: &IgnoreAuthority,
    ) {
        if self.stopped() {
            return;
        }
        let virtual_dir = if rel_dir.as_os_str().is_empty() {
            self.src_canon.to_path_buf()
        } else {
            self.src_canon.join(rel_dir)
        };

        // Load `.gitignore` directly from `dir_fd` (`O_NOFOLLOW`, no pathname I/O).
        // Fail closed for this subtree if `.gitignore` exceeds the size bound or
        // cannot be safely evaluated.
        let mut pushed_ignore = false;
        match load_gitignore_at_fd(dir_fd, &virtual_dir, MAX_INCLUDE_FILE_BYTES) {
            Ok(Some(gi)) => {
                ignore_stack.push(gi);
                pushed_ignore = true;
            }
            Ok(None) => {}
            Err(error) => {
                let gi_rel = if rel_dir.as_os_str().is_empty() {
                    ".gitignore".to_owned()
                } else {
                    rel_dir.join(".gitignore").to_string_lossy().into_owned()
                };
                self.report.record_skip(gi_rel, error);
                return;
            }
        }

        let entries = match sorted_dir_entries_fd(dir_fd) {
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

        for (name, kind) in entries {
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
            let virtual_path = self.src_canon.join(&rel);
            let is_dir = kind == DirEntryKind::Dir;
            // Carry inherited directory exclusion into subdirectories that hold
            // a force-tracked file so ignored untracked siblings are not lost.
            let ignored = parent_ignored || is_gitignored(ignore_stack, &virtual_path, is_dir);

            if is_dir {
                let Ok(child_fd) = openat_dir_nofollow(dir_fd, &name) else {
                    continue;
                };
                if ignored && !tracked_dirs.contains(&rel) {
                    if self.matcher.could_match_inside(&rel) {
                        self.walk_ignored_dir_direct(child_fd, &rel, authority);
                    }
                } else {
                    self.walk_jj_dir(
                        child_fd.as_raw_fd(),
                        &rel,
                        ignored,
                        tracked_dirs,
                        ignore_stack,
                        authority,
                    );
                }
            } else if ignored && !src_tracked.contains(&rel) && self.matcher.is_file_included(&rel)
            {
                self.copy_candidate(&rel, authority, false);
            }
        }

        if pushed_ignore {
            ignore_stack.pop();
        }
    }

    /// Recursively walk and copy matched files inside a directory known to be
    /// entirely ignored and untracked, strictly via held directory FDs and
    /// stopping immediately once copy caps are reached.
    fn walk_ignored_dir_direct(
        &mut self,
        start_fd: OwnedFd,
        root_rel: &Path,
        authority: &IgnoreAuthority,
    ) {
        let mut stack: Vec<(OwnedFd, PathBuf)> = vec![(start_fd, root_rel.to_path_buf())];
        while let Some((dir_fd, rel_dir)) = stack.pop() {
            if self.stopped() {
                break;
            }
            if self.is_inside_dest(&rel_dir) {
                continue;
            }
            let Ok(entries) = sorted_dir_entries_fd(dir_fd.as_raw_fd()) else {
                continue;
            };
            let mut subdirs = Vec::new();
            for (name, kind) in entries {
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
                if kind == DirEntryKind::Dir {
                    if self.matcher.could_match_inside(&rel)
                        && let Ok(child_fd) = openat_dir_nofollow(dir_fd.as_raw_fd(), &name)
                    {
                        subdirs.push((child_fd, rel));
                    }
                } else if self.matcher.is_file_included(&rel) {
                    self.copy_candidate(&rel, authority, false);
                }
            }
            for sub in subdirs.into_iter().rev() {
                stack.push(sub);
            }
        }
    }

    /// Validate and copy one matched, ignored candidate file from `src_root_fd`
    /// into `dst_root_fd`, anchored to directory file descriptors throughout.
    /// Stages into a VCS-invisible `0700` sibling staging directory on the same
    /// filesystem, sets final mode via `fchmod`, and publishes atomically via
    /// exclusive `linkat`.
    fn copy_candidate(
        &mut self,
        rel: &Path,
        authority: &IgnoreAuthority,
        dst_already_verified: bool,
    ) {
        let rel_display = rel.to_string_lossy().into_owned();
        if !is_safe_relative_path(rel) || self.is_inside_dest(rel) {
            self.report.record_skip(rel_display, "unsafe path");
            return;
        }

        // Open source strictly via `openat(..., O_NOFOLLOW)` anchored to `src_root_fd`.
        let (src_file, resolved_rel, src_meta, followed_symlink, src_parents) =
            match open_contained_source_file(self.src_root_fd, self.src_canon, rel) {
                Ok(opened) => opened,
                Err(reason) => {
                    self.report.record_skip(rel_display, reason);
                    return;
                }
            };

        // If a symlink was followed, require its resolved target to ALSO be
        // ignored and untracked in the source repository (never copy tracked
        // files or metadata via an ignored symlink alias).
        if followed_symlink {
            if !is_safe_relative_path(&resolved_rel) {
                self.report.record_skip(rel_display, "symlink points into VCS metadata");
                return;
            }
            match authority.is_ignored_in(self.src_root_fd, self.src_canon, false, &resolved_rel) {
                Ok(true) => {}
                Ok(false) => {
                    self.report.record_skip(rel_display, "symlink target is not ignored");
                    return;
                }
                Err(reason) => {
                    self.report.record_skip(rel_display, reason);
                    return;
                }
            }
        }

        // Require the destination path to also be ignored and untracked under
        // the destination worktree's revision (a branch that removed `.env`
        // from `.gitignore` must not receive a stageable secret).
        if !dst_already_verified {
            match authority.is_ignored_in(self.dst_root_fd, self.dst_canon, true, rel) {
                Ok(true) => {}
                Ok(false) => {
                    self.report.record_skip(rel_display, "not ignored in destination worktree");
                    return;
                }
                Err(reason) => {
                    self.report.record_skip(rel_display, reason);
                    return;
                }
            }
        }

        let src_file_perm = DirPerm::from_meta(&src_meta);

        // Anchor parent directory traversal/creation strictly to `dst_root_fd`,
        // preserving restrictive source parent directory modes and rejecting
        // pre-existing destination parents whose permissions or group ownership
        // would broaden non-owner traversal access.
        let rel_parent = rel.parent().unwrap_or_else(|| Path::new(""));
        let dst_parent_fd = match open_or_create_dest_parent(
            self.dst_root_fd,
            self.dst_ancestors,
            self.dst_root_perm,
            self.src_root_fd,
            self.src_ancestors,
            self.src_root_perm,
            rel_parent,
            &src_parents,
            src_file_perm.mode,
        ) {
            Ok(fd) => fd,
            Err(reason) => {
                self.report.record_skip(rel_display, reason);
                return;
            }
        };
        let Some(leaf_os) = rel.file_name() else {
            self.report.record_skip(rel_display, "missing filename");
            return;
        };
        let leaf_cstr = match cstring_os(leaf_os) {
            Ok(c) => c,
            Err(reason) => {
                self.report.record_skip(rel_display, reason);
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
            self.report.record_skip(rel_display, SKIP_REASON_ALREADY_EXISTS);
            return;
        }

        // Enforce file count and total size limits before creating staging file.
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

        let stage_dir_fd = match self.ensure_staging_dir_fd() {
            Ok(fd) => fd,
            Err(reason) => {
                self.report.record_skip(rel_display, reason);
                return;
            }
        };

        match stage_and_publish_file(
            stage_dir_fd,
            dst_parent_fd.as_raw_fd(),
            &leaf_cstr,
            src_file,
            remaining_bytes,
            src_file_perm,
            &mut self.staging_seq,
        ) {
            StagePublishOutcome::Published(copied) => {
                self.copied_bytes = self.copied_bytes.saturating_add(copied);
                self.report.copied.push(rel_display);
            }
            StagePublishOutcome::ExceededLimit => {
                self.report.limit_reached =
                    Some(format!("size limit ({}) reached", format_bytes(self.limits.max_bytes)));
            }
            StagePublishOutcome::AlreadyExists => {
                self.report.record_skip(rel_display, SKIP_REASON_ALREADY_EXISTS);
            }
            StagePublishOutcome::Failed(reason) => {
                self.report.record_skip(rel_display, reason);
            }
        }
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirEntryKind {
    Dir,
    Other,
}

/// List directory entries strictly from the already-opened `dir_fd` using
/// `fdopendir`/`readdir` (never following symlinks and never re-opening by
/// pathname).
fn sorted_dir_entries_fd(dir_fd: RawFd) -> io::Result<Vec<(OsString, DirEntryKind)>> {
    let dup_fd = dup_fd_cloexec(dir_fd)?;
    let raw_dup = dup_fd.as_raw_fd();
    unsafe {
        libc::lseek(raw_dup, 0, libc::SEEK_SET);
    }
    // `fdopendir` takes ownership of `raw_dup` on success; release `OwnedFd`
    // only after `fdopendir` succeeds so it is always closed on failure.
    let dirp = unsafe { libc::fdopendir(raw_dup) };
    if dirp.is_null() {
        return Err(io::Error::last_os_error());
    }
    std::mem::forget(dup_fd);
    struct DirGuard(*mut libc::DIR);
    impl Drop for DirGuard {
        fn drop(&mut self) {
            unsafe {
                libc::closedir(self.0);
            }
        }
    }
    let _guard = DirGuard(dirp);

    let mut out = Vec::new();
    loop {
        let entry = unsafe { libc::readdir(dirp) };
        if entry.is_null() {
            break;
        }
        let d = unsafe { &*entry };
        let name_bytes = unsafe { std::ffi::CStr::from_ptr(d.d_name.as_ptr()) }.to_bytes();
        if name_bytes == b"." || name_bytes == b".." {
            continue;
        }
        let name = OsStr::from_bytes(name_bytes).to_os_string();
        let kind = match d.d_type {
            libc::DT_DIR => DirEntryKind::Dir,
            libc::DT_UNKNOWN => {
                let mut st: libc::stat = unsafe { std::mem::zeroed() };
                let rc = unsafe {
                    libc::fstatat(dir_fd, d.d_name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW)
                };
                if rc == 0 && (st.st_mode & libc::S_IFMT) == libc::S_IFDIR {
                    DirEntryKind::Dir
                } else {
                    DirEntryKind::Other
                }
            }
            _ => DirEntryKind::Other,
        };
        out.push((name, kind));
    }
    out.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    Ok(out)
}

/// Ask Git in one batch which paths in `rels` are both ignored and untracked
/// in the pinned directory `dir_fd`, comparing exact raw stdout bytes without
/// lossy UTF-8 conversion.
fn git_check_ignored_batch_fd(
    git: &Tool,
    dir_fd: RawFd,
    rels: &[PathBuf],
) -> Result<HashSet<PathBuf>, String> {
    if rels.is_empty() {
        return Ok(HashSet::new());
    }
    let mut stdin = Vec::new();
    for rel in rels {
        stdin.extend_from_slice(rel.as_os_str().as_bytes());
        stdin.push(0);
    }
    let (code, stdout, stderr) = git
        .output_raw_in_dir_fd(&["check-ignore", "-z", "--stdin"], dir_fd, &[], Some(&stdin))
        .map_err(|error| format!("git check-ignore failed: {error}"))?;
    match code {
        0 => {
            let mut ignored = HashSet::new();
            for raw in stdout.split(|&b| b == 0) {
                if !raw.is_empty() {
                    ignored.insert(PathBuf::from(OsStr::from_bytes(raw)));
                }
            }
            Ok(ignored)
        }
        1 => Ok(HashSet::new()),
        code => {
            let detail = stderr.trim();
            Err(if detail.is_empty() {
                format!("git check-ignore failed (exit {code})")
            } else {
                format!("git check-ignore failed: {detail}")
            })
        }
    }
}

/// Ask Git whether `rel` is both ignored and untracked in the pinned directory
/// `dir_fd`, verifying exact raw stdout bytes.
fn git_is_path_ignored_fd(git: &Tool, dir_fd: RawFd, rel: &Path) -> Result<bool, String> {
    let mut stdin = rel.as_os_str().as_bytes().to_vec();
    stdin.push(0);
    let (code, stdout, stderr) = git
        .output_raw_in_dir_fd(&["check-ignore", "-z", "--stdin"], dir_fd, &[], Some(&stdin))
        .map_err(|error| format!("git check-ignore failed: {error}"))?;
    match code {
        0 => Ok(stdout.split(|&b| b == 0).any(|raw| raw == rel.as_os_str().as_bytes())),
        1 => Ok(false),
        code => {
            let detail = stderr.trim();
            Err(if detail.is_empty() {
                format!("git check-ignore failed (exit {code})")
            } else {
                format!("git check-ignore failed: {detail}")
            })
        }
    }
}

/// Parse a `.gitignore` or `.git/info/exclude` file from an already-opened FD
/// (strictly regular file, zero pathname I/O). Reads up to `max_bytes + 1`
/// bytes and returns `Err` on overflow so a truncated `.gitignore` can never
/// miss a later negation rule (e.g. `!.env`).
fn load_gitignore_from_file_fd(
    file_fd: OwnedFd,
    virtual_dir: &Path,
    max_bytes: u64,
) -> Result<Option<Gitignore>, String> {
    let file = File::from(file_fd);
    let meta = file.metadata().map_err(|e| format!("could not inspect ignore file: {e}"))?;
    if !meta.is_file() {
        return Err("ignore file is not a regular file".to_owned());
    }
    let mut buf = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| format!("could not read ignore file: {e}"))?;
    if buf.len() as u64 > max_bytes {
        return Err(format!(
            "ignore file exceeds {} size limit; ignore policy is indeterminate",
            format_bytes(max_bytes)
        ));
    }
    let text = String::from_utf8_lossy(&buf);
    let mut builder = GitignoreBuilder::new(virtual_dir);
    for line in text.lines() {
        let _ = builder.add_line(None, line);
    }
    let gi = builder.build().map_err(|e| format!("could not compile ignore file: {e}"))?;
    Ok((!gi.is_empty()).then_some(gi))
}

/// Load `.gitignore` directly inside `dir_fd` (`O_NOFOLLOW`, regular file only).
/// Returns `Ok(None)` only when `.gitignore` does not exist; propagates an
/// error on symlinks, read failures, or size-limit overflow so callers fail
/// closed rather than evaluating an incomplete ignore policy.
fn load_gitignore_at_fd(
    dir_fd: RawFd,
    virtual_dir: &Path,
    max_bytes: u64,
) -> Result<Option<Gitignore>, String> {
    match openat_file_nofollow(dir_fd, OsStr::new(".gitignore")) {
        Ok(file_fd) => load_gitignore_from_file_fd(file_fd, virtual_dir, max_bytes),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err)
            if err.raw_os_error() == Some(libc::ELOOP)
                || (err.raw_os_error() == Some(libc::ENOTDIR)
                    && is_symlink_at(dir_fd, OsStr::new(".gitignore"))) =>
        {
            Err(".gitignore is a symlink; ignore policy is indeterminate".to_owned())
        }
        Err(err) => Err(format!("could not open .gitignore: {err}")),
    }
}

/// Load global gitignore plus `.git/info/exclude` anchored strictly to `root_fd`.
fn base_gitignores_fd(
    root_fd: RawFd,
    virtual_root: &Path,
    max_bytes: u64,
) -> Result<Vec<Gitignore>, String> {
    let mut base = Vec::new();
    let (global_ignore, _) = Gitignore::global();
    if !global_ignore.is_empty() {
        base.push(global_ignore);
    }
    if let Ok(git_fd) = openat_dir_nofollow(root_fd, OsStr::new(".git"))
        && let Ok(info_fd) = openat_dir_nofollow(git_fd.as_raw_fd(), OsStr::new("info"))
    {
        match openat_file_nofollow(info_fd.as_raw_fd(), OsStr::new("exclude")) {
            Ok(excl_fd) => {
                if let Some(gi) = load_gitignore_from_file_fd(excl_fd, virtual_root, max_bytes)? {
                    base.push(gi);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(format!("could not open .git/info/exclude: {err}")),
        }
    }
    Ok(base)
}

/// Evaluate whether `rel` is ignored in the pinned checkout `root_fd` by
/// walking ancestor directories and reading `.gitignore` files strictly through
/// `openat(..., O_NOFOLLOW)` anchored to `root_fd` (zero pathname I/O, immune
/// to root replacement after pinning). Propagates `Err` if any `.gitignore`
/// along the path overflows `max_bytes` or cannot be evaluated completely.
fn is_gitignored_in_tree_fd(
    root_fd: RawFd,
    virtual_root: &Path,
    base: &[Gitignore],
    rel: &Path,
    max_bytes: u64,
) -> Result<bool, String> {
    let mut stack = base.to_vec();
    let mut virtual_current = virtual_root.to_path_buf();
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

    if let Some(gi) = load_gitignore_at_fd(root_fd, &virtual_current, max_bytes)? {
        stack.push(gi);
    }
    let mut cur_dir_fd: Option<OwnedFd> = None;
    let mut dir_walk_alive = true;
    for comp in &parents {
        virtual_current.push(comp);
        if is_gitignored(&stack, &virtual_current, true) {
            return Ok(true);
        }
        if dir_walk_alive {
            let parent_fd = cur_dir_fd.as_ref().map_or(root_fd, AsRawFd::as_raw_fd);
            match openat_dir_nofollow(parent_fd, comp) {
                Ok(child_fd) => {
                    if let Some(gi) =
                        load_gitignore_at_fd(child_fd.as_raw_fd(), &virtual_current, max_bytes)?
                    {
                        stack.push(gi);
                    }
                    cur_dir_fd = Some(child_fd);
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    dir_walk_alive = false;
                }
                Err(err) => {
                    return Err(format!("could not inspect directory for .gitignore: {err}"));
                }
            }
        }
    }
    let virtual_file = virtual_root.join(rel);
    Ok(is_gitignored(&stack, &virtual_file, false))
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
/// bound directly to `dir_fd` (`fchdir`) and using a NUL-delimited template so
/// filenames with leading/trailing spaces are preserved verbatim. Fails closed
/// on error.
fn jj_tracked_files_fd(jj: &Tool, dir_fd: RawFd) -> Result<HashSet<PathBuf>, String> {
    let args = [
        "--no-pager",
        "--color=never",
        "file",
        "list",
        "--ignore-working-copy",
        "-T",
        r#"path ++ "\0""#,
    ];
    let (code, stdout, stderr) =
        jj.output_raw_in_dir_fd(&args, dir_fd, &[], None).map_err(|error| error.0)?;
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
    fn refuses_parent_traversal_backslashes_drives_and_git_metadata() {
        let (_guard, root) = scratch();
        let repo = git_repo(&root, "app");
        fs::write(root.join("outside.secret"), "TOP_SECRET").unwrap();
        fs::write(repo.join(".gitignore"), ".env\n").unwrap();
        fs::write(
            repo.join(".worktreeinclude"),
            "../outside.secret\n\
             /../outside.secret\n\
             /sub/../../outside.secret\n\
             !/../outside.secret\n\
             sub/../../outside.secret\n\
             C:\\Windows\\win.ini\n\
             /C:/Windows/win.ini\n\
             \\\\server\\share\\.env\n\
             \\etc\\passwd\n\
             sub\\file.env\n\
             \\/etc/passwd\n\
             //etc/passwd\n\
             /\n\
             .git/config\n\
             /.git/config\n\
             sub/.git/config\n\
             .jj/repo\n\
             /.jj/repo\n\
             /etc/passwd\n\
             /.env\n",
        )
        .unwrap();
        sh(&repo, "git add .gitignore .worktreeinclude && git commit -q -m setup");
        fs::write(repo.join(".env"), "SAFE=1\n").unwrap();

        let dst = root.join("wt");
        make_worktree(&repo, &dst);

        let report =
            copy_worktree_includes(&repo, &dst, VcsType::Git, &tool("git"), CopyLimits::default())
                .unwrap();

        // `/.env` is valid root-anchored gitignore syntax; `/etc/passwd` is
        // root-anchored to `<repo>/etc/passwd` (never touches host `/etc/passwd`!).
        assert_eq!(report.copied, [".env"]);
        assert!(!dst.join("etc/passwd").exists(), "/etc/passwd must never read host filesystem");
        assert!(!dst.join("outside.secret").exists());
        assert_eq!(report.skipped.len(), 18, "unexpected skipped: {:?}", report.skipped);
        for pat in [
            "../outside.secret",
            "/../outside.secret",
            "/sub/../../outside.secret",
            "!/../outside.secret",
            "sub/../../outside.secret",
        ] {
            assert!(
                report.skipped.iter().any(|s| s.path == pat && s.reason.contains("..")),
                "expected '..' skip for {pat}: {:?}",
                report.skipped
            );
        }
        for pat in ["C:\\Windows\\win.ini", "/C:/Windows/win.ini"] {
            assert!(
                report.skipped.iter().any(|s| s.path == pat && s.reason.contains("drive")),
                "expected drive skip for {pat}: {:?}",
                report.skipped
            );
        }
        for pat in ["\\\\server\\share\\.env", "\\etc\\passwd", "sub\\file.env", "\\/etc/passwd"] {
            assert!(
                report.skipped.iter().any(|s| s.path == pat && s.reason.contains("backslash")),
                "expected backslash skip for {pat}: {:?}",
                report.skipped
            );
        }
        for pat in ["//etc/passwd", "/"] {
            assert!(
                report.skipped.iter().any(|s| s.path == pat && s.reason.contains("root-anchored")),
                "expected invalid root-anchored skip for {pat}: {:?}",
                report.skipped
            );
        }
        for pat in [".git/config", "/.git/config", "sub/.git/config", ".jj/repo", "/.jj/repo"] {
            assert!(
                report.skipped.iter().any(|s| s.path == pat && s.reason.contains("VCS")),
                "expected VCS metadata skip for {pat}: {:?}",
                report.skipped
            );
        }
        assert!(dst.join(".git").is_file(), "worktree .git pointer must stay untouched");
    }

    #[test]
    fn root_anchored_leading_slash_vs_unanchored_patterns() {
        let (_guard, root) = scratch();
        let repo = git_repo(&root, "app");
        fs::write(repo.join(".gitignore"), ".env\n*.secret\nconfig/\npackages/\nprivate/\n")
            .unwrap();
        fs::write(
            repo.join(".worktreeinclude"),
            "# Root-anchored file: matches only root `.env`, NOT `packages/web/.env`\n\
             /.env\n\
             # Root-anchored nested file: matches only `config/local.json`, NOT `packages/config/local.json`\n\
             /config/local.json\n\
             # Unanchored glob: matches anywhere, with root-anchored negation `!/private/`\n\
             *.secret\n\
             !/private/\n",
        )
        .unwrap();
        sh(&repo, "git add .gitignore .worktreeinclude && git commit -q -m setup");

        // Root `.env` vs nested `packages/web/.env`
        fs::write(repo.join(".env"), "ROOT_ENV=1\n").unwrap();
        fs::create_dir_all(repo.join("packages/web")).unwrap();
        fs::write(repo.join("packages/web/.env"), "NESTED_ENV=1\n").unwrap();

        // Root `config/local.json` vs nested `packages/config/local.json`
        fs::create_dir_all(repo.join("config")).unwrap();
        fs::write(repo.join("config/local.json"), "{\"root\":true}\n").unwrap();
        fs::create_dir_all(repo.join("packages/config")).unwrap();
        fs::write(repo.join("packages/config/local.json"), "{\"nested\":true}\n").unwrap();

        // Root `private/top.secret` (excluded by `!/private/`) vs nested `packages/private/ok.secret` (kept!)
        fs::create_dir_all(repo.join("private")).unwrap();
        fs::write(repo.join("private/top.secret"), "EXCLUDED\n").unwrap();
        fs::create_dir_all(repo.join("packages/private")).unwrap();
        fs::write(repo.join("packages/private/ok.secret"), "INCLUDED\n").unwrap();

        let dst = root.join("wt");
        make_worktree(&repo, &dst);

        let report =
            copy_worktree_includes(&repo, &dst, VcsType::Git, &tool("git"), CopyLimits::default())
                .unwrap();

        assert_eq!(
            report.copied,
            [".env", "config/local.json", "packages/private/ok.secret"],
            "unexpected copied/skipped: {report:?}"
        );
        assert!(report.skipped.is_empty(), "unexpected skipped: {:?}", report.skipped);
        assert!(dst.join(".env").exists());
        assert!(!dst.join("packages/web/.env").exists(), "/.env must NOT match nested .env");
        assert!(dst.join("config/local.json").exists());
        assert!(
            !dst.join("packages/config/local.json").exists(),
            "/config/local.json must NOT match nested path"
        );
        assert!(!dst.join("private/top.secret").exists(), "!/private/ must exclude root private/");
        assert!(
            dst.join("packages/private/ok.secret").exists(),
            "!/private/ must NOT exclude nested packages/private/"
        );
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
        let src_fd = open_dir_fd(&repo).unwrap();
        let err = open_or_create_dest_parent(
            dst_fd.as_raw_fd(),
            &[],
            DirPerm { mode: 0o755, uid: 0, gid: 0 },
            src_fd.as_raw_fd(),
            &[],
            DirPerm { mode: 0o755, uid: 0, gid: 0 },
            Path::new("dst-escape"),
            &[DirPerm { mode: 0o755, uid: 0, gid: 0 }],
            0o644,
        )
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
            let mut seq = 0u64;
            let (probe, probe_name) = create_staging_file_at(dir_fd.as_raw_fd(), &mut seq).unwrap();
            let initial_mode = probe.metadata().unwrap().permissions().mode() & 0o777;
            assert_eq!(initial_mode, 0o600, "newly created staging file must start 0600");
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
        sh(&repo, &format!("jj --quiet workspace add '{}' --name feature -r @-", dst.display()));

        let report =
            copy_worktree_includes(&repo, &dst, VcsType::Jj, &tool("jj"), CopyLimits::default())
                .unwrap();

        assert_eq!(report.copied, [".env", "local/ok.txt"]);
        assert_eq!(fs::read_to_string(dst.join(".env")).unwrap(), "JJ_ENV=1\n");
        assert_eq!(fs::read_to_string(dst.join("local/ok.txt")).unwrap(), "ok\n");
        assert!(!dst.join("local/skip.txt").exists());
        assert_eq!(fs::read_to_string(dst.join(" spaced.txt")).unwrap(), "tracked\n");

        // Failing `jj` must fail closed and copy nothing.
        let dst2 = root.join("jj-ws-fail");
        sh(&repo, &format!("jj --quiet workspace add '{}' --name fail-ws -r @-", dst2.display()));
        let bad_jj = Tool::new("jj", Some("/usr/bin/false".into()), resolver());
        let fail_report =
            copy_worktree_includes(&repo, &dst2, VcsType::Jj, &bad_jj, CopyLimits::default())
                .unwrap();
        assert!(fail_report.copied.is_empty());
        assert!(!dst2.join(".env").exists());
        assert!(
            fail_report
                .skipped
                .iter()
                .any(|s| s.reason.contains("jj workspace") || s.reason.contains("tracked jj files")),
            "unexpected fail_report: {:?}",
            fail_report.skipped
        );
        // Also verify `jj_tracked_files_fd` itself fails closed on command error.
        let dst2_pinned = open_pinned_dir(&dst2).unwrap();
        assert!(jj_tracked_files_fd(&bad_jj, dst2_pinned.fd.as_raw_fd()).is_err());
    }

    #[test]
    fn preserves_private_parent_dir_mode_and_refuses_permission_broadening() {
        let (_guard, root) = scratch();
        let repo = git_repo(&root, "app");
        fs::write(repo.join(".gitignore"), "private/\npreexisting/\ntraverse-only/\n").unwrap();
        fs::write(repo.join(".worktreeinclude"), "private/**\npreexisting/**\ntraverse-only/**\n")
            .unwrap();
        sh(&repo, "git add .gitignore .worktreeinclude && git commit -q -m setup");

        // 0700 source directory holding a 0644 secret file.
        let priv_dir = repo.join("private");
        fs::create_dir_all(&priv_dir).unwrap();
        fs::set_permissions(&priv_dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(priv_dir.join("secret.env"), "SECRET=1\n").unwrap();
        fs::set_permissions(priv_dir.join("secret.env"), fs::Permissions::from_mode(0o644))
            .unwrap();

        // Second 0700 source directory where destination already has a 0755 dir.
        let pre_dir = repo.join("preexisting");
        fs::create_dir_all(&pre_dir).unwrap();
        fs::set_permissions(&pre_dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(pre_dir.join("leak.env"), "LEAK=1\n").unwrap();
        fs::set_permissions(pre_dir.join("leak.env"), fs::Permissions::from_mode(0o644)).unwrap();

        // Third 0700 source directory where destination already has a 0711 (search-only)
        // dir: POSIX still allows opening a known 0644 filename by name!
        let trav_dir = repo.join("traverse-only");
        fs::create_dir_all(&trav_dir).unwrap();
        fs::set_permissions(&trav_dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(trav_dir.join("leak2.env"), "LEAK2=1\n").unwrap();
        fs::set_permissions(trav_dir.join("leak2.env"), fs::Permissions::from_mode(0o644)).unwrap();

        let dst = root.join("wt");
        make_worktree(&repo, &dst);
        fs::create_dir_all(dst.join("preexisting")).unwrap();
        fs::set_permissions(dst.join("preexisting"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::create_dir_all(dst.join("traverse-only")).unwrap();
        fs::set_permissions(dst.join("traverse-only"), fs::Permissions::from_mode(0o711)).unwrap();

        let report =
            copy_worktree_includes(&repo, &dst, VcsType::Git, &tool("git"), CopyLimits::default())
                .unwrap();

        // Newly created `private/` MUST keep 0700 (not 0755).
        assert_eq!(report.copied, ["private/secret.env"]);
        let dst_priv_mode = fs::metadata(dst.join("private")).unwrap().permissions().mode() & 0o777;
        assert_eq!(dst_priv_mode, 0o700, "private parent dir must not widen to 0755");

        // Pre-existing 0755 AND 0711 dirs must both refuse copying 0644 files from 0700 source.
        assert!(!dst.join("preexisting/leak.env").exists());
        assert!(!dst.join("traverse-only/leak2.env").exists());
        assert!(
            report
                .skipped
                .iter()
                .any(|s| s.path == "preexisting/leak.env" && s.reason.contains("broader")),
            "unexpected skipped: {:?}",
            report.skipped
        );
        assert!(
            report
                .skipped
                .iter()
                .any(|s| s.path == "traverse-only/leak2.env" && s.reason.contains("broader")),
            "0711 destination dir must also be refused as broader traversal: {:?}",
            report.skipped
        );
    }

    #[test]
    fn refuses_symlinked_or_replaced_worktree_roots() {
        let (_guard, root) = scratch();
        let repo = git_repo(&root, "app");
        fs::write(repo.join(".gitignore"), ".env\n").unwrap();
        fs::write(repo.join(".worktreeinclude"), ".env\n").unwrap();
        sh(&repo, "git add .gitignore .worktreeinclude && git commit -q -m setup");
        fs::write(repo.join(".env"), "NO=1\n").unwrap();

        let dst = root.join("wt");
        make_worktree(&repo, &dst);

        // Symlinked source root must be refused immediately.
        let src_link = root.join("src-link");
        symlink(&repo, &src_link).unwrap();
        let report = copy_worktree_includes(
            &src_link,
            &dst,
            VcsType::Git,
            &tool("git"),
            CopyLimits::default(),
        )
        .unwrap();
        assert!(report.copied.is_empty());
        assert!(!dst.join(".env").exists());
        assert!(report.skipped[0].reason.contains("symlink"), "{:?}", report.skipped);

        // Replacing a pinned directory at its pathname cannot redirect a VCS
        // subprocess bound to the pinned FD via `fchdir`.
        let repo_a = git_repo(&root, "repo-a");
        fs::write(repo_a.join(".gitignore"), "only-in-a.env\n").unwrap();
        sh(&repo_a, "git add .gitignore && git commit -q -m a");

        let repo_b = git_repo(&root, "repo-b");
        fs::write(repo_b.join(".gitignore"), "only-in-b.env\n").unwrap();
        sh(&repo_b, "git add .gitignore && git commit -q -m b");

        let pinned_a = open_pinned_dir(&repo_a).unwrap();

        // Swap `repo-b` into `repo-a`'s pathname!
        fs::rename(&repo_a, root.join("repo-a-moved")).unwrap();
        fs::rename(&repo_b, &repo_a).unwrap();
        // `git_check_ignored_batch_fd` runs via `fchdir(pinned_a.fd)` and MUST
        // still see `repo_a`'s ignore rules, NOT `repo_b`'s!
        let ignored = git_check_ignored_batch_fd(
            &tool("git"),
            pinned_a.fd.as_raw_fd(),
            &[PathBuf::from("only-in-a.env"), PathBuf::from("only-in-b.env")],
        )
        .unwrap();
        assert!(ignored.contains(&PathBuf::from("only-in-a.env")));
        assert!(!ignored.contains(&PathBuf::from("only-in-b.env")));
    }

    #[test]
    fn staging_occurs_outside_worktree_linkat_preserves_competing_leaf_and_check_ignore_uses_raw_bytes()
     {
        let (_guard, root) = scratch();
        let repo = git_repo(&root, "app");
        // Exact leaf ignore rule for `.env` only — any temp file placed inside
        // the worktree would show up as untracked in `git status`.
        fs::write(repo.join(".gitignore"), ".env\n").unwrap();
        sh(&repo, "git add .gitignore && git commit -q -m setup");
        fs::write(repo.join(".env"), "TOP_SECRET=1\n").unwrap();

        let dst = root.join("wt");
        make_worktree(&repo, &dst);
        let dst_pinned = open_pinned_dir(&dst).unwrap();
        let stage_dir = StagingDir::create_for_dest(
            dst_pinned.fd.as_raw_fd(),
            &dst_pinned.canon_path,
            dst_pinned.parent_fd.as_ref().map(AsRawFd::as_raw_fd),
            dst_pinned.id.dev,
            &[std::env::temp_dir()],
        )
        .unwrap();

        // 1. While a secret is staged in `stage_dir`, the worktree itself has
        //    ZERO untracked files (invisible to Git/JJ snapshots even on crash).
        let mut seq = 0u64;
        let (mut staged, staged_name) =
            create_staging_file_at(stage_dir.fd.as_raw_fd(), &mut seq).unwrap();
        staged.write_all(b"IN_FLIGHT_SECRET=1\n").unwrap();
        let status = String::from_utf8(
            std::process::Command::new("git")
                .args(["status", "--porcelain"])
                .current_dir(&dst)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        assert!(status.trim().is_empty(), "staging file must stay outside worktree: {status:?}");
        drop(staged);
        unlink_at(stage_dir.fd.as_raw_fd(), &staged_name);

        // 2. Directly exercise `stage_and_publish_file` when a competing final
        //    `.env` already exists (bypassing any early existence check) -> must
        //    return `AlreadyExists`, preserve the competing file, and clean up staging.
        fs::write(dst.join(".env"), "COMPETING_USER_EDIT\n").unwrap();
        let src_file = File::open(repo.join(".env")).unwrap();
        let src_meta = src_file.metadata().unwrap();
        let leaf = CString::new(".env").unwrap();
        let outcome = stage_and_publish_file(
            stage_dir.fd.as_raw_fd(),
            dst_pinned.fd.as_raw_fd(),
            &leaf,
            src_file,
            1024,
            DirPerm { mode: 0o600, uid: src_meta.uid(), gid: src_meta.gid() },
            &mut seq,
        );
        assert!(matches!(outcome, StagePublishOutcome::AlreadyExists));
        assert_eq!(
            fs::read_to_string(dst.join(".env")).unwrap(),
            "COMPETING_USER_EDIT\n",
            "exclusive linkat must leave competing final file untouched"
        );
        // Drop `stage_dir` and confirm no sibling staging dir remains on disk.
        let stage_dir_name = stage_dir.name.to_string_lossy().into_owned();
        drop(stage_dir);
        assert!(
            !root.join(&stage_dir_name).exists(),
            "empty sibling staging directory should be cleaned up on drop"
        );

        // 3. Raw-byte `git_check_ignored_batch_fd` does NOT collapse invalid
        //    UTF-8 bytes (`0xff`) onto a valid `U+FFFD` sibling filename.
        let raw_git = root.join("raw-git-mock");
        fs::write(&raw_git, "#!/bin/sh\nprintf 'bad-\\377.env\\0'\nexit 0\n").unwrap();
        fs::set_permissions(&raw_git, fs::Permissions::from_mode(0o755)).unwrap();
        let mock_tool = Tool::new("git", Some(raw_git.to_string_lossy().into_owned()), resolver());
        let bad_bytes = PathBuf::from(OsStr::from_bytes(b"bad-\xff.env"));
        let replacement_char = PathBuf::from("bad-\u{FFFD}.env");
        let ignored = git_check_ignored_batch_fd(
            &mock_tool,
            dst_pinned.fd.as_raw_fd(),
            &[bad_bytes.clone(), replacement_char.clone()],
        )
        .unwrap();
        assert!(ignored.contains(&bad_bytes), "raw non-UTF-8 path must match exact bytes");
        assert!(
            !ignored.contains(&replacement_char),
            "valid U+FFFD sibling must NEVER collide with raw 0xff bytes"
        );
    }

    #[test]
    fn staging_publish_never_deletes_competing_final_file_and_supports_escaped_literals_and_batching()
     {
        let (_guard, root) = scratch();
        let repo = git_repo(&root, "app");
        fs::write(repo.join(".gitignore"), "\\#note.txt\n\\!bang.txt\nrejected/\n").unwrap();
        fs::write(repo.join(".worktreeinclude"), "\\#note.txt\n\\!bang.txt\nrejected/**\n")
            .unwrap();
        sh(&repo, "git add .gitignore .worktreeinclude && git commit -q -m setup");

        // Destination branch removes `rejected/` from `.gitignore` so 120 files are rejected.
        sh(&repo, "git checkout -q -b drop-rejected");
        fs::write(repo.join(".gitignore"), "\\#note.txt\n\\!bang.txt\n").unwrap();
        sh(&repo, "git add .gitignore && git commit -q -m drop");
        sh(&repo, "git checkout -q main");

        fs::write(repo.join("#note.txt"), "hash\n").unwrap();
        fs::write(repo.join("!bang.txt"), "bang\n").unwrap();
        fs::create_dir_all(repo.join("rejected")).unwrap();
        for i in 0..120 {
            fs::write(repo.join(format!("rejected/f-{i:03}.txt")), "x").unwrap();
        }

        let dst = root.join("wt");
        sh(&repo, &format!("git worktree add -q '{}' drop-rejected", dst.display()));
        // Pre-create a competing `#note.txt` in destination; exclusive linkat must leave it untouched.
        fs::write(dst.join("#note.txt"), "EXISTING\n").unwrap();

        // Count `git check-ignore` invocations with a tiny wrapper script.
        let count_file = root.join("check-ignore-count");
        let real_git = resolver().resolve("git", None).unwrap();
        let git_counter = root.join("git-counter");
        fs::write(
            &git_counter,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"check-ignore\" ]; then\n  echo x >> '{}'\nfi\nexec '{}' \"$@\"\n",
                count_file.display(),
                real_git.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&git_counter, fs::Permissions::from_mode(0o755)).unwrap();
        let counted_git =
            Tool::new("git", Some(git_counter.to_string_lossy().into_owned()), resolver());

        let report =
            copy_worktree_includes(&repo, &dst, VcsType::Git, &counted_git, CopyLimits::default())
                .unwrap();

        assert_eq!(report.copied, ["!bang.txt"]);
        assert_eq!(fs::read_to_string(dst.join("!bang.txt")).unwrap(), "bang\n");
        assert_eq!(
            fs::read_to_string(dst.join("#note.txt")).unwrap(),
            "EXISTING\n",
            "competing destination file must survive untouched"
        );
        // 120 rejected + 1 existing = 121 total skipped, capped at MAX_SKIPPED_DETAILS retained.
        assert_eq!(report.total_skipped(), 121);
        assert_eq!(report.skipped.len(), MAX_SKIPPED_DETAILS);
        assert_eq!(report.skipped_overflow, 21);
        // Batched check-ignore ran ONCE (not 122 times!).
        let calls = fs::read_to_string(&count_file).unwrap().lines().count();
        assert_eq!(calls, 1, "expected 1 batched git check-ignore call, got {calls}");
    }

    #[test]
    fn jj_ignored_directory_with_tracked_file_still_copies_ignored_sibling() {
        if !has("jj") {
            return;
        }
        let (_guard, root) = scratch();
        let repo = root.join("jj-mixed");
        fs::create_dir_all(&repo).unwrap();
        sh(
            &repo,
            "jj --quiet git init . && mkdir -p cfg && echo tracked > cfg/tracked.txt && jj --quiet status && printf 'cfg/\\n' > .gitignore && printf 'cfg/**\\n' > .worktreeinclude && jj --quiet describe -m first && jj --quiet bookmark create main -r @ && jj --quiet new",
        );
        fs::write(repo.join("cfg/secret.env"), "S=1\n").unwrap();

        let dst = root.join("jj-mixed-ws");
        sh(&repo, &format!("jj --quiet workspace add '{}' --name feat -r @-", dst.display()));

        let report =
            copy_worktree_includes(&repo, &dst, VcsType::Jj, &tool("jj"), CopyLimits::default())
                .unwrap();
        assert_eq!(report.copied, ["cfg/secret.env"]);
        assert_eq!(fs::read_to_string(dst.join("cfg/secret.env")).unwrap(), "S=1\n");
        assert_eq!(fs::read_to_string(dst.join("cfg/tracked.txt")).unwrap(), "tracked\n");
    }

    #[test]
    fn group_ownership_mismatch_in_traversal_and_staged_file_is_refused() {
        let alice = 501u32;
        let bob = 502u32;
        let group_a = 100u32;
        let group_b = 200u32;

        // 0640 secret under 0750 group A -> pre-existing 0750 group B: REFUSED!
        let err = check_dest_access_policy_for_euid(
            &[
                DirPerm { mode: 0o755, uid: alice, gid: group_a },
                DirPerm { mode: 0o750, uid: alice, gid: group_a },
            ],
            DirPerm { mode: 0o640, uid: alice, gid: group_a },
            &[
                DirPerm { mode: 0o755, uid: alice, gid: group_b },
                DirPerm { mode: 0o750, uid: alice, gid: group_b },
            ],
            group_b,
            alice,
        )
        .expect_err("distinct destination directory group must be refused");
        assert!(err.contains("broader"), "unexpected error: {err}");

        // 0644 file under 0750 group A -> pre-existing 0750 group B: ALSO REFUSED
        // because group B could traverse and open via `other` (`0o004`).
        check_dest_access_policy_for_euid(
            &[
                DirPerm { mode: 0o755, uid: alice, gid: group_a },
                DirPerm { mode: 0o750, uid: alice, gid: group_a },
            ],
            DirPerm { mode: 0o644, uid: alice, gid: group_a },
            &[
                DirPerm { mode: 0o755, uid: alice, gid: group_b },
                DirPerm { mode: 0o750, uid: alice, gid: group_b },
            ],
            group_b,
            alice,
        )
        .expect_err("0644 under 0750 group A must not copy under 0750 group B");

        // Distinct destination directory OWNER outside group A:
        // Source ancestor owned by Alice (0750/group A), destination ancestor
        // owned by Bob (0770/group A), both checkouts 0755, file 0644.
        // Bob (even outside group A!) can traverse Bob's own 0770 directory and
        // read the 0644 credential, whereas Bob could NOT traverse Alice's 0750!
        let err = check_dest_access_policy_for_euid(
            &[
                DirPerm { mode: 0o755, uid: 0, gid: 0 },
                DirPerm { mode: 0o750, uid: alice, gid: group_a },
                DirPerm { mode: 0o755, uid: alice, gid: group_a },
            ],
            DirPerm { mode: 0o644, uid: alice, gid: group_a },
            &[
                DirPerm { mode: 0o755, uid: 0, gid: 0 },
                DirPerm { mode: 0o770, uid: bob, gid: group_a },
                DirPerm { mode: 0o755, uid: alice, gid: group_a },
            ],
            group_a,
            alice,
        )
        .expect_err("distinct destination owner Bob must be refused for 0644");
        assert!(err.contains("broader"), "unexpected error: {err}");

        // Distinct owner Bob with 0700 destination ancestor vs Alice 0700 source:
        // Bob can traverse Bob's 0700 dir, so 0644 must ALSO be refused!
        check_dest_access_policy_for_euid(
            &[DirPerm { mode: 0o700, uid: alice, gid: group_a }],
            DirPerm { mode: 0o644, uid: alice, gid: group_a },
            &[DirPerm { mode: 0o700, uid: bob, gid: group_a }],
            group_a,
            alice,
        )
        .expect_err("Bob owning 0700 destination dir must be refused for 0644");

        // Same owner Alice (euid) with 0750/group A -> 0770/group A: ALLOWED.
        check_dest_access_policy_for_euid(
            &[
                DirPerm { mode: 0o750, uid: alice, gid: group_a },
                DirPerm { mode: 0o755, uid: alice, gid: group_a },
            ],
            DirPerm { mode: 0o644, uid: alice, gid: group_a },
            &[
                DirPerm { mode: 0o770, uid: alice, gid: group_a },
                DirPerm { mode: 0o755, uid: alice, gid: group_a },
            ],
            group_a,
            alice,
        )
        .expect("same owner Alice with same group A should be allowed");

        // 0640 file under 0755 -> 0755, but staged file inherited group B: REFUSED!
        let err = check_dest_access_policy_for_euid(
            &[DirPerm { mode: 0o755, uid: alice, gid: group_a }],
            DirPerm { mode: 0o640, uid: alice, gid: group_a },
            &[DirPerm { mode: 0o755, uid: alice, gid: group_b }],
            group_b,
            alice,
        )
        .expect_err("staged file with different GID must be refused for 0640");
        assert!(err.contains("group ownership"), "unexpected error: {err}");

        // 0640 file under 0750 group A -> 0750 group A with staged file group A: ALLOWED.
        check_dest_access_policy_for_euid(
            &[
                DirPerm { mode: 0o755, uid: alice, gid: group_a },
                DirPerm { mode: 0o750, uid: alice, gid: group_a },
            ],
            DirPerm { mode: 0o640, uid: alice, gid: group_a },
            &[
                DirPerm { mode: 0o755, uid: alice, gid: group_b },
                DirPerm { mode: 0o750, uid: alice, gid: group_a },
            ],
            group_a,
            alice,
        )
        .expect("matching group traversal and file GID should be allowed");

        // 0640 file under 0750 group A -> 0700 (Alice) with matching file GID: ALLOWED.
        check_dest_access_policy_for_euid(
            &[
                DirPerm { mode: 0o755, uid: alice, gid: group_a },
                DirPerm { mode: 0o750, uid: alice, gid: group_a },
            ],
            DirPerm { mode: 0o640, uid: alice, gid: group_a },
            &[
                DirPerm { mode: 0o755, uid: alice, gid: group_b },
                DirPerm { mode: 0o700, uid: alice, gid: group_b },
            ],
            group_a,
            alice,
        )
        .expect("stricter 0700 destination dir with matching file GID should be allowed");

        // 0644 file (group == other) under 0755 -> 0755: ALLOWED regardless of GID/UID.
        check_dest_access_policy_for_euid(
            &[DirPerm { mode: 0o755, uid: alice, gid: group_a }],
            DirPerm { mode: 0o644, uid: alice, gid: group_a },
            &[DirPerm { mode: 0o755, uid: bob, gid: group_b }],
            group_b,
            alice,
        )
        .expect("0644 under 0755 has identical access for all users");

        // 0600 file under Alice 0750 group A -> Bob 0770 group A: ALLOWED (no non-owner bits).
        check_dest_access_policy_for_euid(
            &[DirPerm { mode: 0o750, uid: alice, gid: group_a }],
            DirPerm { mode: 0o600, uid: alice, gid: group_a },
            &[DirPerm { mode: 0o770, uid: bob, gid: group_a }],
            group_b,
            alice,
        )
        .expect("0600 file grants no non-owner access even if Bob owns destination dir");

        // Real OS-level check when the current user belongs to >=2 distinct groups.
        let mut gids = [0 as libc::gid_t; 64];
        let count = unsafe { libc::getgroups(gids.len() as libc::c_int, gids.as_mut_ptr()) };
        if count >= 2 {
            let mut distinct: Vec<u32> = gids[..count as usize].to_vec();
            distinct.sort_unstable();
            distinct.dedup();
            if distinct.len() >= 2 {
                let (ga, gb) = (distinct[0], distinct[1]);
                let (_guard, root) = scratch();
                let repo = git_repo(&root, "app");
                fs::write(repo.join(".gitignore"), "grp/\n").unwrap();
                fs::write(repo.join(".worktreeinclude"), "grp/**\n").unwrap();
                sh(&repo, "git add .gitignore .worktreeinclude && git commit -q -m setup");

                let src_grp = repo.join("grp");
                fs::create_dir_all(&src_grp).unwrap();
                fs::write(src_grp.join("cred.env"), "GROUP_SECRET=1\n").unwrap();
                let c_src = CString::new(src_grp.as_os_str().as_bytes()).unwrap();
                let c_file = CString::new(src_grp.join("cred.env").as_os_str().as_bytes()).unwrap();
                let rc1 = unsafe { libc::chown(c_src.as_ptr(), (!0u32) as libc::uid_t, ga) };
                let rc2 = unsafe { libc::chown(c_file.as_ptr(), (!0u32) as libc::uid_t, ga) };
                fs::set_permissions(&src_grp, fs::Permissions::from_mode(0o750)).unwrap();
                fs::set_permissions(src_grp.join("cred.env"), fs::Permissions::from_mode(0o640))
                    .unwrap();

                let dst = root.join("wt");
                make_worktree(&repo, &dst);
                let dst_grp = dst.join("grp");
                fs::create_dir_all(&dst_grp).unwrap();
                let c_dst = CString::new(dst_grp.as_os_str().as_bytes()).unwrap();
                let rc3 = unsafe { libc::chown(c_dst.as_ptr(), (!0u32) as libc::uid_t, gb) };
                fs::set_permissions(&dst_grp, fs::Permissions::from_mode(0o750)).unwrap();

                if rc1 == 0 && rc2 == 0 && rc3 == 0 {
                    let report = copy_worktree_includes(
                        &repo,
                        &dst,
                        VcsType::Git,
                        &tool("git"),
                        CopyLimits::default(),
                    )
                    .unwrap();
                    assert!(
                        report.copied.is_empty(),
                        "0640 under 0750 group {ga} must NOT copy into 0750 group {gb}: {report:?}"
                    );
                    assert!(!dst_grp.join("cred.env").exists());
                    assert!(
                        report
                            .skipped
                            .iter()
                            .any(|s| s.path == "grp/cred.env" && s.reason.contains("broader")),
                        "unexpected skipped: {:?}",
                        report.skipped
                    );
                }
            }
        }
    }

    #[test]
    fn staging_stays_invisible_to_enclosing_checkout_and_fails_closed_without_safe_dir() {
        let (_guard, root) = scratch();
        // Enclosing Git repo whose `.gitignore` ignores ONLY `.env` (NOT `nested/`
        // or staging directories).
        let enclosing = git_repo(&root, "enclosing");
        fs::write(enclosing.join(".gitignore"), ".env\n").unwrap();
        fs::write(enclosing.join(".worktreeinclude"), ".env\n").unwrap();
        sh(&enclosing, "git add .gitignore .worktreeinclude && git commit -q -m setup");
        fs::write(enclosing.join(".env"), "ENCLOSED_SECRET=1\n").unwrap();

        let nested_parent = enclosing.join("nested");
        fs::create_dir_all(&nested_parent).unwrap();
        let nested_dst = nested_parent.join("wt");
        make_worktree(&enclosing, &nested_dst);

        let dst_pinned = open_pinned_dir(&nested_dst).unwrap();
        let dst_parent_fd = dst_pinned.parent_fd.as_ref().unwrap().as_raw_fd();
        assert!(
            is_inside_any_vcs(dst_parent_fd),
            "nested worktree parent must be detected as inside enclosing Git checkout"
        );

        // StagingDir::create_for_dest MUST NOT place its staging dir inside
        // `enclosing/nested/`! It must choose a VCS-invisible same-FS dir (e.g.
        // `$TMPDIR` outside `enclosing`).
        let stage_dir = StagingDir::create_for_dest(
            dst_pinned.fd.as_raw_fd(),
            &dst_pinned.canon_path,
            Some(dst_parent_fd),
            dst_pinned.id.dev,
            &[std::env::temp_dir()],
        )
        .unwrap();
        let stage_canon = fd_real_path(stage_dir.fd.as_raw_fd()).unwrap();
        let enclosing_canon = fd_real_path(open_dir_fd(&enclosing).unwrap().as_raw_fd()).unwrap();
        assert!(
            !stage_canon.starts_with(&enclosing_canon),
            "staging dir {} must sit outside enclosing checkout {}",
            stage_canon.display(),
            enclosing_canon.display()
        );

        let mut seq = 0u64;
        let (mut staged, staged_name) =
            create_staging_file_at(stage_dir.fd.as_raw_fd(), &mut seq).unwrap();
        staged.write_all(b"IN_FLIGHT_SECRET=1\n").unwrap();

        // Neither `nested_dst` nor `enclosing` sees any staging dir/file!
        let dst_status = String::from_utf8(
            std::process::Command::new("git")
                .args(["status", "--porcelain"])
                .current_dir(&nested_dst)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        assert!(dst_status.trim().is_empty(), "nested dst saw staging file: {dst_status:?}");
        let enclosing_status = String::from_utf8(
            std::process::Command::new("git")
                .args(["status", "--porcelain", "--untracked-files=all"])
                .current_dir(&enclosing)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        assert!(
            !enclosing_status.contains(".tempest-inc-stage"),
            "enclosing checkout must NEVER see staging dir/file: {enclosing_status:?}"
        );
        drop(staged);
        unlink_at(stage_dir.fd.as_raw_fd(), &staged_name);
        drop(stage_dir);

        // End-to-end copy still works into the nested worktree!
        let report = copy_worktree_includes(
            &enclosing,
            &nested_dst,
            VcsType::Git,
            &tool("git"),
            CopyLimits::default(),
        )
        .unwrap();
        assert_eq!(report.copied, [".env"]);
        assert_eq!(fs::read_to_string(nested_dst.join(".env")).unwrap(), "ENCLOSED_SECRET=1\n");

        // Fail closed when NO VCS-invisible same-FS staging dir is available
        // (simulate a nested directory without `.git` and with no external temp dirs).
        let bare_nested = enclosing.join("nested/no-git-ws");
        fs::create_dir_all(&bare_nested).unwrap();
        let bare_pinned = open_pinned_dir(&bare_nested).unwrap();
        let err = StagingDir::create_for_dest(
            bare_pinned.fd.as_raw_fd(),
            &bare_pinned.canon_path,
            bare_pinned.parent_fd.as_ref().map(AsRawFd::as_raw_fd),
            bare_pinned.id.dev,
            &[],
        )
        .err()
        .expect("must fail closed when no VCS-invisible same-FS staging dir exists");
        assert!(err.contains("no VCS-invisible"), "unexpected error: {err}");
    }

    #[test]
    fn jj_ignore_policy_stays_bound_to_pinned_fd_across_root_replacement_and_verifies_checkout_identity()
     {
        let (_guard, root) = scratch();

        // 1. Ancestor symlink must be rejected by `open_pinned_dir`.
        let real_parent = root.join("real-parent");
        fs::create_dir_all(real_parent.join("child")).unwrap();
        let link_parent = root.join("link-parent");
        symlink(&real_parent, &link_parent).unwrap();
        let err = open_pinned_dir(&link_parent.join("child"))
            .err()
            .expect("ancestor symlink must be rejected");
        assert!(err.contains("symlink"), "unexpected error: {err}");

        // 2. `PinnedDir::open_child` opens a real child directly from parent FD
        //    and rejects a symlinked child.
        let pinned_parent = open_pinned_dir(&real_parent).unwrap();
        let child_pinned = pinned_parent.open_child(OsStr::new("child")).unwrap();
        assert_eq!(child_pinned.canon_path, pinned_parent.canon_path.join("child"));
        symlink(&real_parent, real_parent.join("bad-child")).unwrap();
        let child_err = pinned_parent
            .open_child(OsStr::new("bad-child"))
            .err()
            .expect("symlinked child must be rejected");
        assert!(child_err.contains("symlink"), "unexpected error: {child_err}");

        // 3. Unrelated Git checkout must fail checkout-identity verification.
        let repo_one = git_repo(&root, "repo-one");
        fs::write(repo_one.join(".gitignore"), ".env\n").unwrap();
        fs::write(repo_one.join(".worktreeinclude"), ".env\n").unwrap();
        sh(&repo_one, "git add .gitignore .worktreeinclude && git commit -q -m setup");
        fs::write(repo_one.join(".env"), "ONE=1\n").unwrap();
        let repo_two = git_repo(&root, "repo-two");
        fs::write(repo_two.join(".gitignore"), ".env\n").unwrap();
        sh(&repo_two, "git add .gitignore && git commit -q -m setup");
        let mismatch = copy_worktree_includes(
            &repo_one,
            &repo_two,
            VcsType::Git,
            &tool("git"),
            CopyLimits::default(),
        )
        .unwrap();
        assert!(mismatch.copied.is_empty());
        assert!(!repo_two.join(".env").exists());
        assert!(
            mismatch.skipped[0].reason.contains("does not belong to source repository"),
            "{:?}",
            mismatch.skipped
        );

        // 4. JJ ignore policy stays anchored to the pinned destination FD even
        //    if the destination pathname is renamed and replaced with a
        //    directory whose `.gitignore` ignores `.env`!
        if !has("jj") {
            return;
        }
        let jj_src = root.join("jj-src");
        fs::create_dir_all(&jj_src).unwrap();
        sh(
            &jj_src,
            "jj --quiet git init . && printf '.env\\n' > .gitignore && printf '.env\\n' > .worktreeinclude && jj --quiet describe -m first && jj --quiet bookmark create main -r @ && jj --quiet new",
        );
        // Create a second commit that removes `.env` from `.gitignore`.
        sh(&jj_src, "printf '' > .gitignore && jj --quiet describe -m drop-ignore");
        let jj_dst = root.join("jj-dst");
        sh(&jj_src, &format!("jj --quiet workspace add '{}' --name dst -r @", jj_dst.display()));
        // Move main workspace back to `main` where `.env` IS ignored.
        sh(&jj_src, "jj --quiet new main");
        fs::write(jj_src.join(".env"), "JJ_SECRET=1\n").unwrap();

        let src_pinned = open_pinned_dir(&jj_src).unwrap();
        let dst_pinned = open_pinned_dir(&jj_dst).unwrap();

        // Replace `jj_dst`'s pathname on disk with an attacker directory whose
        // `.gitignore` DOES ignore `.env`!
        let moved_dst = root.join("jj-dst-moved");
        fs::rename(&jj_dst, &moved_dst).unwrap();
        fs::create_dir_all(&jj_dst).unwrap();
        fs::write(jj_dst.join(".gitignore"), ".env\n").unwrap();

        // FD-anchored ignore check MUST consult the original pinned `dst_pinned.fd`
        // (empty `.gitignore` -> false), NOT the replacement directory at `jj_dst`!
        let base_dst = base_gitignores_fd(
            dst_pinned.fd.as_raw_fd(),
            &dst_pinned.canon_path,
            MAX_INCLUDE_FILE_BYTES,
        )
        .unwrap();
        assert!(
            !is_gitignored_in_tree_fd(
                dst_pinned.fd.as_raw_fd(),
                &dst_pinned.canon_path,
                &base_dst,
                Path::new(".env"),
                MAX_INCLUDE_FILE_BYTES,
            )
            .unwrap(),
            "JJ ignore check must read .gitignore from the pinned FD, not the replaced pathname"
        );

        // Full pinned copy must refuse `.env` and leave the moved original dir clean!
        let report = copy_worktree_includes_pinned(
            src_pinned,
            dst_pinned,
            VcsType::Jj,
            &tool("jj"),
            CopyLimits::default(),
            ExpectedWorktreeIdentity { workspace_name: Some("dst"), ..Default::default() },
        )
        .unwrap();
        assert!(report.copied.is_empty(), "must not copy unignored secret: {report:?}");
        assert!(!moved_dst.join(".env").exists());
        assert!(!jj_dst.join(".env").exists());
        assert!(
            report
                .skipped
                .iter()
                .any(|s| s.path == ".env" && s.reason.contains("not ignored in destination")),
            "unexpected skipped: {:?}",
            report.skipped
        );
    }

    #[test]
    fn refuses_copy_from_private_source_parent_to_shared_destination_parent() {
        // Place the test root under `/tmp` (`/private/tmp` on macOS), whose
        // ancestors are world-traversable, so `private_home (0700)` vs
        // `shared_root (0755)` is the actual controlling ancestor restriction
        // above the two 0755 checkouts.
        let pid = std::process::id();
        let ts = crate::time::now_ms();
        let tmp = if cfg!(target_os = "macos") { "/private/tmp" } else { "/tmp" };
        let base = PathBuf::from(format!("{tmp}/tempest-anc-{pid}-{ts}"));
        fs::create_dir_all(&base).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::set_permissions(
                    self.0.join("private-home"),
                    fs::Permissions::from_mode(0o700),
                );
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(base.clone());
        fs::set_permissions(&base, fs::Permissions::from_mode(0o755)).unwrap();

        let private_home = base.join("private-home");
        let shared_root = base.join("shared-root");
        fs::create_dir_all(&private_home).unwrap();
        fs::create_dir_all(&shared_root).unwrap();
        fs::set_permissions(&private_home, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&shared_root, fs::Permissions::from_mode(0o755)).unwrap();

        let repo = git_repo(&private_home, "app");
        fs::set_permissions(&repo, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(repo.join(".gitignore"), ".env\nstrict.env\n").unwrap();
        fs::write(repo.join(".worktreeinclude"), ".env\nstrict.env\n").unwrap();
        sh(&repo, "git add .gitignore .worktreeinclude && git commit -q -m setup");
        fs::write(repo.join(".env"), "WORLD_READABLE_IF_MOVED=1\n").unwrap();
        fs::set_permissions(repo.join(".env"), fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(repo.join("strict.env"), "OWNER_ONLY=1\n").unwrap();
        fs::set_permissions(repo.join("strict.env"), fs::Permissions::from_mode(0o600)).unwrap();

        let dst = shared_root.join("wt");
        make_worktree(&repo, &dst);
        fs::set_permissions(&dst, fs::Permissions::from_mode(0o755)).unwrap();

        let report =
            copy_worktree_includes(&repo, &dst, VcsType::Git, &tool("git"), CopyLimits::default())
                .unwrap();

        // 0644 root-level `.env` protected only by `private-home (0700)` MUST be
        // refused when copied into `shared-root (0755) / wt (0755)`!
        assert_eq!(report.copied, ["strict.env"]);
        assert!(!dst.join(".env").exists(), "0644 file under 0700 parent must not leak to 0755");
        assert!(
            report.skipped.iter().any(|s| s.path == ".env" && s.reason.contains("broader")),
            "unexpected skipped: {:?}",
            report.skipped
        );
    }

    #[test]
    fn refuses_substituted_sibling_git_worktree_and_jj_workspace() {
        let (_guard, root) = scratch();
        // 1. Git: create a pre-existing sibling worktree (`wt-sibling`),
        //    snapshot pre-existing `.git/worktrees/*` registrations, reserve
        //    an empty directory for `wt-expected`, create `wt-expected`, then
        //    substitute `wt-sibling` using `git worktree move` (which updates
        //    Git's back-pointer!). BOTH the pre-reserved inode check AND the
        //    pre-existing gitdir registration check must independently refuse!
        let repo = git_repo(&root, "app");
        fs::write(repo.join(".gitignore"), ".env\n").unwrap();
        fs::write(repo.join(".worktreeinclude"), ".env\n").unwrap();
        sh(&repo, "git add .gitignore .worktreeinclude && git commit -q -m setup");
        fs::write(repo.join(".env"), "GIT_SECRET=1\n").unwrap();

        let wt_sibling = root.join("wt-sibling");
        sh(&repo, &format!("git worktree add -q '{}' -b b-sibling", wt_sibling.display()));

        let src_before = open_pinned_dir(&repo).unwrap();
        let pre_existing = snapshot_git_worktree_dirs(&src_before).unwrap();
        let parent_pinned = open_pinned_dir(&root).unwrap();
        let reserved =
            parent_pinned.reserve_empty_child(OsStr::new("wt-expected")).unwrap().unwrap();
        let reserved_id = reserved.id();

        let wt_expected = root.join("wt-expected");
        sh(&repo, &format!("git worktree add -q '{}' -b b-expected", wt_expected.display()));

        // Substitute `wt-sibling` into `wt-expected` using Git's OWN `worktree move`
        // so `.git/worktrees/wt-sibling/gitdir` is updated to `wt-expected/.git`!
        sh(&repo, &format!("git worktree remove --force '{}'", wt_expected.display()));
        sh(
            &repo,
            &format!("git worktree move '{}' '{}'", wt_sibling.display(), wt_expected.display()),
        );

        // 1a. Pre-reserved inode check catches the `git worktree move` substitution
        //     (keeping `reserved` open guarantees the kernel cannot reuse its inode).
        let report_inode = copy_worktree_includes_pinned(
            open_pinned_dir(&repo).unwrap(),
            open_pinned_dir(&wt_expected).unwrap(),
            VcsType::Git,
            &tool("git"),
            CopyLimits::default(),
            ExpectedWorktreeIdentity {
                workspace_name: Some("wt-expected"),
                expected_dir_id: Some(reserved_id),
                ..Default::default()
            },
        )
        .unwrap();
        drop(reserved);
        assert!(
            report_inode.copied.is_empty(),
            "inode check must refuse moved sibling: {report_inode:?}"
        );
        assert!(!wt_expected.join(".env").exists());
        assert!(
            report_inode.skipped[0].reason.contains("inode does not match"),
            "unexpected inode reason: {:?}",
            report_inode.skipped
        );

        // 1b. Pre-existing gitdir registration snapshot ALSO independently catches
        //     `git worktree move` even without the inode check!
        let report_reg = copy_worktree_includes_pinned(
            open_pinned_dir(&repo).unwrap(),
            open_pinned_dir(&wt_expected).unwrap(),
            VcsType::Git,
            &tool("git"),
            CopyLimits::default(),
            ExpectedWorktreeIdentity {
                workspace_name: Some("wt-expected"),
                pre_existing_gitdirs: Some(&pre_existing),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            report_reg.copied.is_empty(),
            "registration check must refuse moved sibling: {report_reg:?}"
        );
        assert!(!wt_expected.join(".env").exists());
        assert!(
            report_reg.skipped[0].reason.contains("pre-existing git registration"),
            "unexpected registration reason: {:?}",
            report_reg.skipped
        );

        // 2. Jujutsu: create two sibling workspaces of the SAME JJ repository,
        //    swap `ws-sibling` into `ws-expected`'s path, and verify the
        //    per-workspace identity check rejects the substitution!
        if !has("jj") {
            return;
        }
        let jj_repo = root.join("jj-app");
        fs::create_dir_all(&jj_repo).unwrap();
        sh(
            &jj_repo,
            "jj --quiet git init . && printf '.env\\n' > .gitignore && printf '.env\\n' > .worktreeinclude && jj --quiet describe -m first && jj --quiet bookmark create main -r @ && jj --quiet new",
        );
        fs::write(jj_repo.join(".env"), "JJ_SECRET=1\n").unwrap();

        let ws_expected = root.join("ws-expected");
        let ws_sibling = root.join("ws-sibling");
        sh(
            &jj_repo,
            &format!("jj --quiet workspace add '{}' --name ws-expected", ws_expected.display()),
        );
        sh(
            &jj_repo,
            &format!("jj --quiet workspace add '{}' --name ws-sibling", ws_sibling.display()),
        );

        fs::rename(&ws_expected, root.join("ws-expected-aside")).unwrap();
        fs::rename(&ws_sibling, &ws_expected).unwrap();

        let jj_src_pinned = open_pinned_dir(&jj_repo).unwrap();
        let jj_dst_pinned = open_pinned_dir(&ws_expected).unwrap();
        let jj_report = copy_worktree_includes_pinned(
            jj_src_pinned,
            jj_dst_pinned,
            VcsType::Jj,
            &tool("jj"),
            CopyLimits::default(),
            ExpectedWorktreeIdentity { workspace_name: Some("ws-expected"), ..Default::default() },
        )
        .unwrap();
        assert!(jj_report.copied.is_empty(), "must refuse substituted JJ sibling: {jj_report:?}");
        assert!(!ws_expected.join(".env").exists());
        assert!(
            jj_report.skipped[0].reason.contains("does not match expected workspace 'ws-expected'"),
            "unexpected JJ reason: {:?}",
            jj_report.skipped
        );
    }

    #[test]
    fn jj_oversized_gitignore_with_negation_past_limit_fails_closed() {
        if !has("jj") {
            return;
        }
        let (_guard, root) = scratch();
        let repo = root.join("jj-big-gi");
        fs::create_dir_all(&repo).unwrap();
        sh(
            &repo,
            "jj --quiet git init . && printf '.env\\n' > .gitignore && printf '.env\\n' > .worktreeinclude && jj --quiet describe -m first && jj --quiet bookmark create main -r @ && jj --quiet new",
        );

        // Build a destination `.gitignore` > 1 MiB whose early rule ignores
        // `.env`, followed by > 1 MiB of comments, followed by `!.env` past
        // the `MAX_INCLUDE_FILE_BYTES` boundary!
        let mut oversized = String::with_capacity((MAX_INCLUDE_FILE_BYTES as usize) + 4096);
        oversized.push_str(".env\n");
        let comment_line = "# padding comment line to exceed the 1 MiB ignore loader bound\n";
        while (oversized.len() as u64) <= MAX_INCLUDE_FILE_BYTES + 128 {
            oversized.push_str(comment_line);
        }
        oversized.push_str("!.env\n");
        fs::write(repo.join(".gitignore"), &oversized).unwrap();
        sh(&repo, "jj --quiet describe -m big-gi");

        let dst = root.join("jj-big-gi-ws");
        sh(&repo, &format!("jj --quiet workspace add '{}' --name big-ws -r @", dst.display()));

        // Move source workspace back to `main` where `.gitignore` is tiny and ignores `.env`.
        sh(&repo, "jj --quiet new main");
        fs::write(repo.join(".env"), "MUST_NOT_COPY=1\n").unwrap();

        // Direct FD loader must return `Err` (indeterminate policy), NOT `Ok(true)`.
        let dst_pinned = open_pinned_dir(&dst).unwrap();
        let base = base_gitignores_fd(
            dst_pinned.fd.as_raw_fd(),
            &dst_pinned.canon_path,
            MAX_INCLUDE_FILE_BYTES,
        )
        .unwrap();
        let err = is_gitignored_in_tree_fd(
            dst_pinned.fd.as_raw_fd(),
            &dst_pinned.canon_path,
            &base,
            Path::new(".env"),
            MAX_INCLUDE_FILE_BYTES,
        )
        .expect_err("oversized destination .gitignore must fail closed");
        assert!(err.contains("indeterminate"), "unexpected error: {err}");

        // End-to-end copy must refuse `.env` and leave destination clean!
        let report =
            copy_worktree_includes(&repo, &dst, VcsType::Jj, &tool("jj"), CopyLimits::default())
                .unwrap();
        assert!(report.copied.is_empty(), "must not copy when destination .gitignore overflows");
        assert!(!dst.join(".env").exists());
        assert!(
            report.skipped.iter().any(|s| s.path == ".env" && s.reason.contains("indeterminate")),
            "unexpected skipped: {:?}",
            report.skipped
        );
    }
}
