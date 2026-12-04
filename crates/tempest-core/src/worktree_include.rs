//! Copying gitignored files matched by `.worktreeinclude` into a newly created
//! worktree (or Jujutsu workspace).
//!
//! Matches the convention shared by Claude Code, Codex, and Orca:
//! `.worktreeinclude` sits at the root of the repository's main checkout and
//! uses `.gitignore`-style patterns (`#` comments, globs, directory patterns,
//! `!` negations). Only files that are **both** matched by `.worktreeinclude`
//! and ignored by the VCS are copied; tracked files are already checked out
//! and untracked non-ignored files are left alone.
//!
//! Safety invariants enforced on every copy:
//! - Refuse patterns containing `..` segments or absolute paths (leading `/`
//!   or `\` or drive prefixes) and record them as skipped.
//! - Never read `.worktreeinclude` or copy any file from outside the canonical
//!   source checkout, and never write outside the canonical destination
//!   worktree.
//! - Do not follow directory symlinks; refuse file symlinks that escape the
//!   source checkout or point to non-regular files.
//! - Never overwrite a file (or symlink/directory) already present in the
//!   destination worktree, using atomic `O_CREAT | O_EXCL | O_NOFOLLOW`.
//! - Skip `.git` and `.jj` metadata unconditionally.
//! - Enforce file count and total byte caps so accidental patterns like
//!   `node_modules/` stop promptly with a clear message.
//! - Preserve Unix rwx file modes (`mode & 0o777`), stripping special bits.
//! - Never fail worktree creation: copy errors are reported as skipped items.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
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

/// Compiled `.worktreeinclude` rules.
struct IncludeMatcher {
    gitignore: Gitignore,
    has_positive_rules: bool,
    /// If true, at least one positive pattern can match inside arbitrary
    /// subdirectories (unanchored name, leading `**`, or glob in first segment).
    can_match_anywhere: bool,
    /// Known literal top-level directory prefixes of anchored positive patterns
    /// (used to avoid descending into unrelated huge ignored dirs like
    /// `node_modules/` when only `config/local/**` is requested).
    anchored_prefixes: Vec<String>,
}

impl IncludeMatcher {
    fn parse(root: &Path, contents: &str, skipped: &mut Vec<SkippedEntry>) -> Self {
        let mut builder = GitignoreBuilder::new(root);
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
            let is_negation = trimmed.starts_with('!');
            if let Err(error) = builder.add_line(None, trimmed) {
                skipped.push(SkippedEntry {
                    path: trimmed.to_owned(),
                    reason: format!("invalid pattern ({error})"),
                });
                continue;
            }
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
                    // Patterns without an internal slash match at any depth in
                    // gitignore syntax (e.g. `.env` matches `sub/.env` too).
                    can_match_anywhere = true;
                }
            }
        }

        let gitignore = builder.build().unwrap_or_else(|_| Gitignore::empty());
        Self { gitignore, has_positive_rules, can_match_anywhere, anchored_prefixes }
    }

    /// Whether a file at `rel_path` (relative to the repository root) is
    /// included by `.worktreeinclude`.
    ///
    /// Evaluates the file first, then each ancestor directory from deepest to
    /// shallowest, so `!config/local/prod.json` cleanly excludes a file even
    /// when `config/local/` matched its parent directory.
    fn is_file_included(&self, rel_path: &Path) -> bool {
        match self.gitignore.matched(rel_path, false) {
            Match::Ignore(_) => return true,
            Match::Whitelist(_) => return false,
            Match::None => {}
        }
        for ancestor in rel_path.ancestors().skip(1) {
            if ancestor.as_os_str().is_empty() {
                break;
            }
            match self.gitignore.matched(ancestor, true) {
                Match::Ignore(_) => return true,
                Match::Whitelist(_) => return false,
                Match::None => {}
            }
        }
        false
    }

    /// Whether any file inside `rel_dir` could possibly match a positive rule.
    fn could_match_inside(&self, rel_dir: &Path) -> bool {
        if !self.has_positive_rules {
            return false;
        }
        if self.can_match_anywhere {
            return true;
        }
        if matches!(self.gitignore.matched(rel_dir, true), Match::Ignore(_)) {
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
    let include_path = source_root.join(WORKTREE_INCLUDE_FILE);
    match fs::symlink_metadata(&include_path) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => {
            return Some(WorktreeIncludeReport {
                copied: Vec::new(),
                skipped: vec![SkippedEntry {
                    path: WORKTREE_INCLUDE_FILE.to_owned(),
                    reason: format!("could not inspect: {error}"),
                }],
                limit_reached: None,
            });
        }
    }

    let (src_canon, dst_canon) = match (fs::canonicalize(source_root), fs::canonicalize(dest_root))
    {
        (Ok(src), Ok(dst)) => (src, dst),
        (Err(error), _) | (_, Err(error)) => {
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

    let mut report = WorktreeIncludeReport::default();

    // Refuse `.worktreeinclude` if it is a symlink escaping the repository or
    // not a regular file, and cap its read size.
    let contents = match read_safe_include_file(&src_canon, &include_path) {
        Ok(contents) => contents,
        Err(reason) => {
            report.skipped.push(SkippedEntry { path: WORKTREE_INCLUDE_FILE.to_owned(), reason });
            return Some(report);
        }
    };

    let matcher = IncludeMatcher::parse(&src_canon, &contents, &mut report.skipped);
    if !matcher.has_positive_rules {
        return (!report.is_empty()).then_some(report);
    }

    let mut copier = Copier {
        src_canon: &src_canon,
        dst_canon: &dst_canon,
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

fn read_safe_include_file(src_canon: &Path, include_path: &Path) -> Result<String, String> {
    let resolved = fs::canonicalize(include_path)
        .map_err(|error| format!("could not resolve {WORKTREE_INCLUDE_FILE}: {error}"))?;
    if !resolved.starts_with(src_canon) {
        return Err("symlink points outside repository".to_owned());
    }
    let meta = fs::metadata(&resolved)
        .map_err(|error| format!("could not stat {WORKTREE_INCLUDE_FILE}: {error}"))?;
    if !meta.is_file() {
        return Err("not a regular file".to_owned());
    }
    let file = File::open(&resolved)
        .map_err(|error| format!("could not open {WORKTREE_INCLUDE_FILE}: {error}"))?;
    let mut buf = Vec::new();
    file.take(MAX_INCLUDE_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|error| format!("could not read {WORKTREE_INCLUDE_FILE}: {error}"))?;
    if buf.len() as u64 > MAX_INCLUDE_FILE_BYTES {
        return Err(format!("exceeds {} size limit", format_bytes(MAX_INCLUDE_FILE_BYTES)));
    }
    String::from_utf8(buf).map_err(|_| "file is not valid UTF-8".to_owned())
}

struct Copier<'a> {
    src_canon: &'a Path,
    dst_canon: &'a Path,
    matcher: &'a IncludeMatcher,
    limits: CopyLimits,
    copied_bytes: u64,
    report: &'a mut WorktreeIncludeReport,
}

impl Copier<'_> {
    fn stopped(&self) -> bool {
        self.report.limit_reached.is_some()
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

        // `git ls-files --ignored --directory` may emit both a directory whose
        // entire subtree is ignored (`packages/`) and descendants inside it
        // (`packages/web/`, `packages/web/.env`). Skip any entry whose ancestor
        // directory is already covered so nothing is visited twice.
        let mut covered_dirs: HashSet<PathBuf> = HashSet::new();
        for (rel, is_dir) in entries {
            if self.stopped() {
                break;
            }
            if !is_safe_relative_path(&rel) {
                continue;
            }
            if rel.ancestors().skip(1).any(|ancestor| covered_dirs.contains(ancestor)) {
                continue;
            }
            if is_dir {
                covered_dirs.insert(rel.clone());
                if self.matcher.could_match_inside(&rel) {
                    self.walk_ignored_dir(&rel);
                }
            } else if self.matcher.is_file_included(&rel) {
                self.copy_candidate(&rel);
            }
        }
    }

    /// Discover ignored untracked files in a Jujutsu repository (colocated or
    /// non-colocated) by reading tracked files from `jj file list` and walking
    /// with `.gitignore` rules.
    fn run_jj(&mut self, jj: &Tool) {
        let tracked = jj_tracked_files(jj, self.src_canon);
        let tracked_dirs: HashSet<PathBuf> = tracked
            .iter()
            .flat_map(|path| path.ancestors().skip(1).map(Path::to_path_buf))
            .filter(|dir| !dir.as_os_str().is_empty())
            .collect();

        // Build base ignore rules (global gitignore + colocated `.git/info/exclude`).
        let mut base_matchers: Vec<Gitignore> = Vec::new();
        let (global_ignore, _) = Gitignore::global();
        if !global_ignore.is_empty() {
            base_matchers.push(global_ignore);
        }
        let info_exclude = self.src_canon.join(".git/info/exclude");
        if info_exclude.is_file() {
            let mut builder = GitignoreBuilder::new(self.src_canon);
            let _ = builder.add(&info_exclude);
            if let Ok(gi) = builder.build()
                && !gi.is_empty()
            {
                base_matchers.push(gi);
            }
        }

        self.walk_jj_dir(Path::new(""), &tracked, &tracked_dirs, &mut base_matchers);
    }

    fn walk_jj_dir(
        &mut self,
        rel_dir: &Path,
        tracked: &HashSet<PathBuf>,
        tracked_dirs: &HashSet<PathBuf>,
        ignore_stack: &mut Vec<Gitignore>,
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
            if !is_safe_relative_path(&rel) {
                continue;
            }
            let abs = self.src_canon.join(&rel);
            let is_dir = file_type.is_dir();
            let ignored = is_gitignored(ignore_stack, &abs, is_dir);

            if is_dir {
                if ignored && !tracked_dirs.contains(&rel) {
                    // Entire subtree is untracked and ignored.
                    if self.matcher.could_match_inside(&rel) {
                        self.walk_ignored_dir(&rel);
                    }
                } else {
                    self.walk_jj_dir(&rel, tracked, tracked_dirs, ignore_stack);
                }
            } else if ignored && !tracked.contains(&rel) && self.matcher.is_file_included(&rel) {
                self.copy_candidate(&rel);
            }
        }

        if pushed_ignore {
            ignore_stack.pop();
        }
    }

    /// Recursively walk a directory known to be entirely ignored and untracked,
    /// without following symlinks and skipping `.git` / `.jj`.
    fn walk_ignored_dir(&mut self, root_rel: &Path) {
        let mut stack: Vec<PathBuf> = vec![root_rel.to_path_buf()];
        while let Some(rel_dir) = stack.pop() {
            if self.stopped() {
                break;
            }
            let abs_dir = self.src_canon.join(&rel_dir);
            // Never descend through a symlinked directory.
            let Ok(dir_meta) = fs::symlink_metadata(&abs_dir) else {
                continue;
            };
            if !dir_meta.file_type().is_dir() {
                continue;
            }
            let Ok(entries) = sorted_dir_entries(&abs_dir) else {
                continue;
            };
            // Push subdirectories in reverse sorted order so popping yields
            // deterministic ascending order.
            let mut subdirs = Vec::new();
            for (name, file_type) in entries {
                if self.stopped() {
                    break;
                }
                if name == ".git" || name == ".jj" {
                    continue;
                }
                let rel = rel_dir.join(&name);
                if !is_safe_relative_path(&rel) {
                    continue;
                }
                if file_type.is_dir() {
                    if self.matcher.could_match_inside(&rel) {
                        subdirs.push(rel);
                    }
                } else if self.matcher.is_file_included(&rel) {
                    self.copy_candidate(&rel);
                }
            }
            for sub in subdirs.into_iter().rev() {
                stack.push(sub);
            }
        }
    }

    /// Validate and copy one matched, ignored candidate file from `src_canon/rel`
    /// into `dst_canon/rel`.
    fn copy_candidate(&mut self, rel: &Path) {
        let rel_display = rel.to_string_lossy().into_owned();
        if !is_safe_relative_path(rel) {
            self.report
                .skipped
                .push(SkippedEntry { path: rel_display, reason: "unsafe path".to_owned() });
            return;
        }

        let src_path = self.src_canon.join(rel);
        let src_lmeta = match fs::symlink_metadata(&src_path) {
            Ok(meta) => meta,
            Err(error) => {
                self.report
                    .skipped
                    .push(SkippedEntry { path: rel_display, reason: error.to_string() });
                return;
            }
        };

        // Resolve and contain the source file inside `src_canon`.
        let src_resolved = match fs::canonicalize(&src_path) {
            Ok(path) => path,
            Err(_) if src_lmeta.file_type().is_symlink() => {
                self.report
                    .skipped
                    .push(SkippedEntry { path: rel_display, reason: "broken symlink".to_owned() });
                return;
            }
            Err(error) => {
                self.report
                    .skipped
                    .push(SkippedEntry { path: rel_display, reason: error.to_string() });
                return;
            }
        };
        if !src_resolved.starts_with(self.src_canon) {
            self.report.skipped.push(SkippedEntry {
                path: rel_display,
                reason: "symlink points outside repository".to_owned(),
            });
            return;
        }
        let src_meta = match fs::metadata(&src_resolved) {
            Ok(meta) => meta,
            Err(error) => {
                self.report
                    .skipped
                    .push(SkippedEntry { path: rel_display, reason: error.to_string() });
                return;
            }
        };
        if !src_meta.is_file() {
            let reason = if src_lmeta.file_type().is_symlink() {
                "symlink does not point to a regular file"
            } else {
                "not a regular file"
            };
            self.report.skipped.push(SkippedEntry { path: rel_display, reason: reason.to_owned() });
            return;
        }

        // Check destination containment (never traverse symlinks in dest) and
        // never overwrite anything already present.
        let dst_path = self.dst_canon.join(rel);
        if let Some(parent) = rel.parent()
            && !parent.as_os_str().is_empty()
            && let Err(reason) = ensure_safe_dest_dirs(self.dst_canon, parent)
        {
            self.report.skipped.push(SkippedEntry { path: rel_display, reason });
            return;
        }
        if let Some(dst_parent) = dst_path.parent() {
            match fs::canonicalize(dst_parent) {
                Ok(parent_canon) if parent_canon.starts_with(self.dst_canon) => {}
                Ok(_) => {
                    self.report.skipped.push(SkippedEntry {
                        path: rel_display,
                        reason: "destination parent escapes worktree".to_owned(),
                    });
                    return;
                }
                Err(error) => {
                    self.report
                        .skipped
                        .push(SkippedEntry { path: rel_display, reason: error.to_string() });
                    return;
                }
            }
        }
        if fs::symlink_metadata(&dst_path).is_ok() {
            self.report
                .skipped
                .push(SkippedEntry { path: rel_display, reason: "already exists".to_owned() });
            return;
        }

        // Enforce file count and total size limits before opening destination.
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

        let src_file = match File::open(&src_resolved) {
            Ok(file) => file,
            Err(error) => {
                self.report
                    .skipped
                    .push(SkippedEntry { path: rel_display, reason: error.to_string() });
                return;
            }
        };

        let mut dst_open = OpenOptions::new();
        dst_open.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            dst_open.custom_flags(libc::O_NOFOLLOW);
        }
        let mut dst_file = match dst_open.open(&dst_path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                self.report
                    .skipped
                    .push(SkippedEntry { path: rel_display, reason: "already exists".to_owned() });
                return;
            }
            Err(error) => {
                self.report
                    .skipped
                    .push(SkippedEntry { path: rel_display, reason: error.to_string() });
                return;
            }
        };

        // Copy with a hard read cap so a file growing concurrently cannot
        // exceed the remaining byte budget.
        let copied = match copy_bounded(src_file, &mut dst_file, remaining_bytes) {
            Ok(CopyOutcome::Copied(bytes)) => bytes,
            Ok(CopyOutcome::ExceededLimit) => {
                drop(dst_file);
                let _ = fs::remove_file(&dst_path);
                self.report.limit_reached =
                    Some(format!("size limit ({}) reached", format_bytes(self.limits.max_bytes)));
                return;
            }
            Err(error) => {
                drop(dst_file);
                let _ = fs::remove_file(&dst_path);
                self.report
                    .skipped
                    .push(SkippedEntry { path: rel_display, reason: error.to_string() });
                return;
            }
        };

        // Preserve Unix rwx permissions (stripping setuid/setgid/sticky bits).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = src_meta.permissions().mode() & 0o777;
            let _ = dst_file.set_permissions(fs::Permissions::from_mode(mode));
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

/// Walk and create parent directory components under `dst_canon`, refusing to
/// traverse any symlink or non-directory component.
fn ensure_safe_dest_dirs(dst_canon: &Path, rel_parent: &Path) -> Result<(), String> {
    let mut current = dst_canon.to_path_buf();
    for component in rel_parent.components() {
        let Component::Normal(name) = component else {
            return Err("unsafe destination path".to_owned());
        };
        current.push(name);
        match fs::symlink_metadata(&current) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err("destination parent is a symlink".to_owned());
                }
                if !meta.file_type().is_dir() {
                    return Err("destination parent is not a directory".to_owned());
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&current).map_err(|error| error.to_string())?;
            }
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(())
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

/// Files currently tracked in Jujutsu's working copy (`@`), without snapshotting.
fn jj_tracked_files(jj: &Tool, repo_root: &Path) -> HashSet<PathBuf> {
    let Ok(output) = jj.output(
        &["--no-pager", "--color=never", "file", "list", "--ignore-working-copy"],
        repo_root,
    ) else {
        return HashSet::new();
    };
    if output.code != 0 {
        return HashSet::new();
    }
    output
        .stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(PathBuf::from)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vcs::test_support::{git_repo, has, scratch, sh, tool};
    #[cfg(unix)]
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn make_worktree(repo: &Path, dst: &Path) {
        sh(repo, &format!("git worktree add -q '{}' -b test-wt", dst.display()));
    }

    #[test]
    fn pattern_matching_comments_globs_directories_and_negation() {
        let (_guard, root) = scratch();
        let repo = git_repo(&root, "app");
        fs::write(repo.join(".gitignore"), ".env\n.env.*\nconfig/\ncerts/\n*.local.json\n")
            .unwrap();
        fs::write(
            repo.join(".worktreeinclude"),
            "# Environment files\n\
             .env\n\
             .env.local\n\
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

        assert_eq!(fs::read_to_string(dst.join(".env")).unwrap(), "KEY=1\n");
        assert_eq!(fs::read_to_string(dst.join(".env.local")).unwrap(), "LOCAL=1\n");
        assert!(!dst.join(".env.other").exists());
        assert_eq!(fs::read_to_string(dst.join("packages/web/.env")).unwrap(), "WEB=1\n");
        assert_eq!(fs::read_to_string(dst.join("config/local/dev.json")).unwrap(), "{}\n");
        assert!(!dst.join("config/local/prod.json").exists(), "negated file must not be copied");
        assert_eq!(fs::read_to_string(dst.join("certs/dev.pem")).unwrap(), "CERT\n");
        assert!(!dst.join("certs/secret.pem").exists(), "negated glob must not be copied");
        assert_eq!(report.summary().as_deref(), Some("Copied 5 files from .worktreeinclude"));
    }

    #[test]
    fn only_ignored_untracked_files_are_copied() {
        let (_guard, root) = scratch();
        let repo = git_repo(&root, "app");
        fs::write(repo.join(".gitignore"), ".env\nforce-tracked.txt\n").unwrap();
        fs::write(repo.join(".worktreeinclude"), "*.txt\n.env\n").unwrap();
        // `force-tracked.txt` matches .gitignore AND .worktreeinclude, but is tracked.
        fs::write(repo.join("force-tracked.txt"), "committed\n").unwrap();
        sh(
            &repo,
            "git add .gitignore .worktreeinclude && git add -f force-tracked.txt && git commit -q -m setup",
        );

        // Modify the tracked file in main checkout; it must NOT overwrite worktree.
        fs::write(repo.join("force-tracked.txt"), "dirty-in-main\n").unwrap();
        // `untracked.txt` matches .worktreeinclude, but is NOT ignored by git.
        fs::write(repo.join("untracked.txt"), "not-ignored\n").unwrap();
        // `.env` is BOTH ignored and matched.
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
        // Broad wildcard must still never copy `.git`.
        assert!(dst.join(".git").is_file(), "worktree .git pointer must stay untouched");
    }

    #[cfg(unix)]
    #[test]
    fn refuses_escaping_symlinks_broken_symlinks_and_dest_symlinks() {
        let (_guard, root) = scratch();
        let repo = git_repo(&root, "app");
        let outside_file = root.join("outside.txt");
        fs::write(&outside_file, "SECRET").unwrap();
        let outside_dir = root.join("outside-dir");
        fs::create_dir_all(&outside_dir).unwrap();
        fs::write(outside_dir.join("inside.env"), "SECRET_DIR").unwrap();

        fs::write(
            repo.join(".gitignore"),
            "escape.env\nbroken.env\ndirlink/\nin-tree-link.env\nreal.env\ndst-escape/a.env\n",
        )
        .unwrap();
        fs::write(repo.join(".worktreeinclude"), "*.env\ndirlink/**\ndst-escape/**\n").unwrap();
        sh(&repo, "git add .gitignore .worktreeinclude && git commit -q -m setup");

        fs::write(repo.join("real.env"), "REAL=1\n").unwrap();
        symlink(&outside_file, repo.join("escape.env")).unwrap();
        symlink(root.join("does-not-exist"), repo.join("broken.env")).unwrap();
        symlink(&outside_dir, repo.join("dirlink")).unwrap();
        symlink(repo.join("real.env"), repo.join("in-tree-link.env")).unwrap();
        fs::create_dir_all(repo.join("dst-escape")).unwrap();
        fs::write(repo.join("dst-escape/a.env"), "PAYLOAD").unwrap();

        let dst = root.join("wt");
        make_worktree(&repo, &dst);
        // Pre-plant a symlink directory in the destination worktree pointing outside.
        symlink(&outside_dir, dst.join("dst-escape")).unwrap();

        let report =
            copy_worktree_includes(&repo, &dst, VcsType::Git, &tool("git"), CopyLimits::default())
                .unwrap();

        assert_eq!(report.copied, ["in-tree-link.env", "real.env"]);
        assert!(!dst.join("escape.env").exists());
        assert!(!dst.join("broken.env").exists());
        assert!(!dst.join("dirlink").exists());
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
                .any(|s| s.path == "dst-escape/a.env" && s.reason.contains("symlink"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn refuses_worktreeinclude_file_that_symlinks_outside_repo() {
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
    }

    #[test]
    fn never_overwrites_existing_files_and_preserves_modes() {
        let (_guard, root) = scratch();
        let repo = git_repo(&root, "app");
        fs::write(repo.join(".gitignore"), ".env\nrun.sh\n").unwrap();
        fs::write(repo.join(".worktreeinclude"), ".env\nrun.sh\n").unwrap();
        sh(&repo, "git add .gitignore .worktreeinclude && git commit -q -m setup");

        fs::write(repo.join(".env"), "FROM_MAIN=1\n").unwrap();
        fs::write(repo.join("run.sh"), "#!/bin/sh\necho hi\n").unwrap();
        #[cfg(unix)]
        {
            fs::set_permissions(repo.join(".env"), fs::Permissions::from_mode(0o600)).unwrap();
            fs::set_permissions(repo.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        }

        let dst = root.join("wt");
        make_worktree(&repo, &dst);
        // Pre-create `.env` in destination so it must not be overwritten.
        fs::write(dst.join(".env"), "EXISTING=1\n").unwrap();

        let report =
            copy_worktree_includes(&repo, &dst, VcsType::Git, &tool("git"), CopyLimits::default())
                .unwrap();

        assert_eq!(report.copied, ["run.sh"]);
        assert_eq!(fs::read_to_string(dst.join(".env")).unwrap(), "EXISTING=1\n");
        assert!(report.skipped.iter().any(|s| s.path == ".env" && s.reason == "already exists"));
        #[cfg(unix)]
        {
            let mode = fs::metadata(dst.join("run.sh")).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755);
        }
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

        // File count cap: stop after 2 files.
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

        // Byte cap: stop before 3rd 100-byte file when limit is 250 bytes.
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
    fn copies_ignored_files_for_jj_workspaces() {
        if !has("jj") {
            eprintln!("skipped: jj is not installed");
            return;
        }
        let (_guard, root) = scratch();
        let repo = root.join("jj-app");
        fs::create_dir_all(&repo).unwrap();
        sh(
            &repo,
            "jj --quiet git init . && printf '.env\\nlocal/\\n' > .gitignore && printf '.env\\n*.txt\\nlocal/\\n!local/skip.txt\\n' > .worktreeinclude && echo tracked > tracked.txt && jj --quiet describe -m first && jj --quiet bookmark create main -r @ && jj --quiet new",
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
        assert_eq!(fs::read_to_string(dst.join("tracked.txt")).unwrap(), "tracked\n");
    }
}
