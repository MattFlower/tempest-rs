//! Instant, deterministic PR comprehension signals:
//! - Machine-verified mechanical file classification (lockfiles, generated, snapshots, pure renames, whitespace-only)
//! - Pure unedited move block detection (within and across files)
//! - Targeted sensitive-surface attention cues (capped to avoid checklist fatigue)
//! - Git familiarity ("new to you") and recent owners ("who to ask")
//! - Full-file context expansion when a local checkout is available
//!
//! Nothing here calls an LLM or depends on GPUI.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use super::unified_diff::DiffFile;
use super::{Tools, run};
use crate::diff::{Row, RowKind};
use crate::vcs::git_changes::ChangeType;

/// Minimum number of non-blank lines required for a block to be classified as
/// a pure unedited move. Prevents false folds on short boilerplate like `}`.
const MIN_MOVE_NONBLANK_LINES: usize = 3;

/// Machine-verified mechanical change reason. Never implies "safe to ignore",
/// only states what a deterministic check proved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MechanicalKind {
    Lockfile,
    Generated,
    Snapshot,
    PureRename,
    WhitespaceOnly,
}

impl MechanicalKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Lockfile => "lockfile",
            Self::Generated => "generated",
            Self::Snapshot => "snapshot",
            Self::PureRename => "pure rename",
            Self::WhitespaceOnly => "whitespace only",
        }
    }
}

/// Direction of a folded pure-move span inside a diff file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveDirection {
    /// Lines removed here and added verbatim at `peer_*`.
    MovedTo,
    /// Lines added here that were removed verbatim from `peer_*`.
    MovedFrom,
}

/// A contiguous run of unedited moved rows inside one [`DiffFile`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MovedSpan {
    /// Inclusive start row index in `DiffFile::rows`.
    pub start_row: usize,
    /// Exclusive end row index in `DiffFile::rows`.
    pub end_row: usize,
    pub direction: MoveDirection,
    /// Index of the matching file in the PR's file slice.
    pub peer_file_index: usize,
    pub peer_path: String,
    /// 1-based line number in the peer file (new line for `MovedTo`, old line for `MovedFrom`).
    pub peer_line: Option<usize>,
    pub line_count: usize,
}

/// High-level category for breaking down a PR's line diff.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FileCategory {
    Implementation,
    Tests,
    Documentation,
    Generated,
}

impl FileCategory {
    pub const ALL: [Self; 4] =
        [Self::Implementation, Self::Tests, Self::Documentation, Self::Generated];

    pub fn label(self) -> &'static str {
        match self {
            Self::Implementation => "Implementation",
            Self::Tests => "Tests",
            Self::Documentation => "Documentation",
            Self::Generated => "Generated",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Implementation => "impl",
            Self::Tests => "tests",
            Self::Documentation => "docs",
            Self::Generated => "generated",
        }
    }
}

/// File and line counts for one category (or for the PR total).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CategoryDiffCount {
    pub files: usize,
    pub additions: usize,
    pub deletions: usize,
}

impl CategoryDiffCount {
    pub fn total_lines(self) -> usize {
        self.additions + self.deletions
    }

    fn record(&mut self, additions: usize, deletions: usize) {
        self.files += 1;
        self.additions += additions;
        self.deletions += deletions;
    }
}

/// PR diff size broken down into Implementation, Tests, Documentation, Generated, and Total.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiffBreakdown {
    pub implementation: CategoryDiffCount,
    pub tests: CategoryDiffCount,
    pub documentation: CategoryDiffCount,
    pub generated: CategoryDiffCount,
    pub total: CategoryDiffCount,
}

impl DiffBreakdown {
    pub fn for_category(self, category: Option<FileCategory>) -> CategoryDiffCount {
        match category {
            Some(FileCategory::Implementation) => self.implementation,
            Some(FileCategory::Tests) => self.tests,
            Some(FileCategory::Documentation) => self.documentation,
            Some(FileCategory::Generated) => self.generated,
            None => self.total,
        }
    }
}

/// Headline line-count breakdown for a PR ("N of M logic lines to read").
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiffLineStats {
    pub total_changed_lines: usize,
    pub mechanical_lines: usize,
    pub pure_moved_lines: usize,
    pub logic_lines_to_read: usize,
}

/// A single, high-signal attention cue triggered by deterministic path/content heuristics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttentionCue {
    pub title: &'static str,
    pub prompt: &'static str,
    pub files: Vec<String>,
}

/// All instant, zero-LLM signals computed directly from a PR's diff.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiffSignals {
    /// Per-file mechanical classification aligned with the PR's file list.
    pub mechanical: Vec<Option<MechanicalKind>>,
    /// Per-file high-level category (Implementation / Tests / Documentation / Generated).
    pub categories: Vec<FileCategory>,
    /// Per-file pure-move spans aligned with the PR's file list, sorted by `start_row`.
    pub moved_spans: Vec<Vec<MovedSpan>>,
    /// PR-wide logic vs. mechanical/moved line counts.
    pub stats: DiffLineStats,
    /// PR-wide Implementation / Tests / Documentation / Generated / Total breakdown.
    pub breakdown: DiffBreakdown,
    /// At most 2 targeted attention cues (Braz et al., ICSE 2022).
    pub attention_cues: Vec<AttentionCue>,
}

impl DiffSignals {
    pub fn is_mechanical(&self, file_index: usize) -> bool {
        self.mechanical.get(file_index).and_then(|m| *m).is_some()
    }

    pub fn moved_line_count(&self, file_index: usize) -> usize {
        self.moved_spans
            .get(file_index)
            .map(|spans| spans.iter().map(|s| s.line_count).sum())
            .unwrap_or(0)
    }
}

/// Compute all instant deterministic signals directly from parsed diff files.
pub fn analyze_diff(files: &[DiffFile]) -> DiffSignals {
    let mechanical: Vec<Option<MechanicalKind>> = files.iter().map(classify_mechanical).collect();
    let categories: Vec<FileCategory> = files
        .iter()
        .enumerate()
        .map(|(idx, file)| classify_file_category(file, mechanical[idx]))
        .collect();
    let moved_spans = detect_pure_moves(files, &mechanical);

    let mut total_changed_lines = 0usize;
    let mut mechanical_lines = 0usize;
    let mut pure_moved_lines = 0usize;
    let mut breakdown = DiffBreakdown::default();

    for (idx, file) in files.iter().enumerate() {
        let changed = file.additions + file.deletions;
        total_changed_lines += changed;
        breakdown.total.record(file.additions, file.deletions);
        match categories[idx] {
            FileCategory::Implementation => {
                breakdown.implementation.record(file.additions, file.deletions);
            }
            FileCategory::Tests => breakdown.tests.record(file.additions, file.deletions),
            FileCategory::Documentation => {
                breakdown.documentation.record(file.additions, file.deletions);
            }
            FileCategory::Generated => breakdown.generated.record(file.additions, file.deletions),
        }
        if mechanical[idx].is_some() {
            mechanical_lines += changed;
        } else {
            let moved: usize = moved_spans[idx].iter().map(|s| s.line_count).sum();
            pure_moved_lines += moved.min(changed);
        }
    }

    let logic_lines_to_read =
        total_changed_lines.saturating_sub(mechanical_lines).saturating_sub(pure_moved_lines);

    let attention_cues = detect_attention_cues(files, &mechanical);

    DiffSignals {
        mechanical,
        categories,
        moved_spans,
        stats: DiffLineStats {
            total_changed_lines,
            mechanical_lines,
            pure_moved_lines,
            logic_lines_to_read,
        },
        breakdown,
        attention_cues,
    }
}

/// Classify a diff file into Implementation, Tests, Documentation, or Generated.
pub fn classify_file_category(file: &DiffFile, mechanical: Option<MechanicalKind>) -> FileCategory {
    if matches!(
        mechanical,
        Some(MechanicalKind::Lockfile | MechanicalKind::Generated | MechanicalKind::Snapshot)
    ) {
        return FileCategory::Generated;
    }
    if is_test_file(&file.path) {
        return FileCategory::Tests;
    }
    if is_doc_path(&file.path) {
        return FileCategory::Documentation;
    }
    FileCategory::Implementation
}

fn is_test_file(path: &str) -> bool {
    if super::blast_radius::is_test_path(path) {
        return true;
    }
    let original_name = path.rsplit('/').next().unwrap_or(path);
    let lower_name = original_name.to_ascii_lowercase();
    matches!(lower_name.as_str(), "tests.rs" | "test.rs")
        || lower_name.ends_with("_tests.rs")
        || lower_name.contains(".stories.")
        || original_name.ends_with("Test.swift")
        || original_name.ends_with("Tests.swift")
        || original_name.ends_with("Spec.swift")
        || original_name.ends_with("Test.cs")
        || original_name.ends_with("Tests.cs")
}

/// Whether `path` is documentation (Markdown, reStructuredText, AsciiDoc,
/// plain-text docs, or standard repo doc files like `README` / `LICENSE`).
pub fn is_doc_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower);
    if matches!(
        name.rsplit_once('.').map(|(_, ext)| ext),
        Some("md" | "mdx" | "markdown" | "rst" | "adoc" | "asciidoc" | "txt" | "org" | "tex")
    ) {
        return true;
    }
    let stem = name.split('.').next().unwrap_or(name);
    matches!(
        stem,
        "readme"
            | "license"
            | "licence"
            | "copying"
            | "changelog"
            | "changes"
            | "contributing"
            | "code_of_conduct"
            | "security"
            | "authors"
            | "notice"
    )
}

/// Classify a file as mechanical ONLY when a deterministic rule proves it.
pub fn classify_mechanical(file: &DiffFile) -> Option<MechanicalKind> {
    let lower = file.path.to_ascii_lowercase();
    let file_name = lower.rsplit('/').next().unwrap_or(&lower);

    if crate::vcs::diff_filter::is_lockfile_name(file_name) {
        return Some(MechanicalKind::Lockfile);
    }

    if lower.ends_with(".snap")
        || lower.ends_with(".snap.new")
        || lower.contains("/__snapshots__/")
        || lower.starts_with("__snapshots__/")
    {
        return Some(MechanicalKind::Snapshot);
    }

    if crate::vcs::diff_filter::is_generated_or_compiled_file_name(file_name)
        || lower.contains(".generated.")
        || lower.contains("_generated.")
        || has_generated_marker(file)
    {
        return Some(MechanicalKind::Generated);
    }

    if file.status == ChangeType::Renamed && file.additions == 0 && file.deletions == 0 {
        return Some(MechanicalKind::PureRename);
    }

    if !file.binary && (file.additions > 0 || file.deletions > 0) && is_whitespace_only(file) {
        return Some(MechanicalKind::WhitespaceOnly);
    }

    None
}

fn has_generated_marker(file: &DiffFile) -> bool {
    file.rows.iter().filter(|r| r.kind != RowKind::Gap).take(8).any(|r| {
        let text = r.text.as_str();
        text.contains("@generated")
            || text.contains("DO NOT EDIT")
            || text.contains("Code generated by")
            || text.contains("AUTO-GENERATED")
    })
}

fn is_whitespace_only(file: &DiffFile) -> bool {
    let mut removed: Vec<String> = Vec::new();
    let mut added: Vec<String> = Vec::new();
    for row in &file.rows {
        match row.kind {
            RowKind::Removed => {
                let compact: String = row.text.split_whitespace().collect();
                if !compact.is_empty() {
                    removed.push(compact);
                }
            }
            RowKind::Added => {
                let compact: String = row.text.split_whitespace().collect();
                if !compact.is_empty() {
                    added.push(compact);
                }
            }
            RowKind::Context | RowKind::Gap => {}
        }
    }
    removed == added
}

#[derive(Clone, Debug)]
struct RawBlock {
    file_index: usize,
    start_row: usize,
    end_row: usize,
    /// Trimmed line text per row in `start_row..end_row`.
    norm_lines: Vec<String>,
    nonblank_count: usize,
    anchor_line: Option<usize>,
}

/// Detect contiguous runs of removed lines that appear verbatim (ignoring
/// leading/trailing indentation) as contiguous runs of added lines elsewhere
/// in the same PR. Matches 1-to-1 longest-first so edited lines never fold.
fn detect_pure_moves(
    files: &[DiffFile],
    mechanical: &[Option<MechanicalKind>],
) -> Vec<Vec<MovedSpan>> {
    let mut removed_blocks = Vec::new();
    let mut added_blocks = Vec::new();

    for (file_index, file) in files.iter().enumerate() {
        if file.binary || mechanical[file_index].is_some() {
            continue;
        }
        collect_contiguous_blocks(file_index, file, RowKind::Removed, &mut removed_blocks);
        collect_contiguous_blocks(file_index, file, RowKind::Added, &mut added_blocks);
    }

    // Sort removed blocks longest-first so whole moved functions match before smaller fragments.
    removed_blocks.sort_by_key(|a| std::cmp::Reverse(a.nonblank_count));

    // Map normalized line sequence -> indices into `added_blocks`.
    let mut added_by_key: HashMap<Vec<String>, Vec<usize>> = HashMap::new();
    for (idx, block) in added_blocks.iter().enumerate() {
        added_by_key.entry(block.norm_lines.clone()).or_default().push(idx);
    }

    let mut used_added = vec![false; added_blocks.len()];
    let mut per_file: Vec<Vec<MovedSpan>> = vec![Vec::new(); files.len()];

    for rem in &removed_blocks {
        let Some(candidates) = added_by_key.get(&rem.norm_lines) else {
            continue;
        };
        let Some(&add_idx) = candidates.iter().find(|&&i| !used_added[i]) else {
            continue;
        };
        let add = &added_blocks[add_idx];
        // Guard against matching the exact same location (impossible across Removed/Added,
        // and we allow in-file moves across hunks or distant lines).
        used_added[add_idx] = true;

        let line_count = rem.end_row - rem.start_row;
        per_file[rem.file_index].push(MovedSpan {
            start_row: rem.start_row,
            end_row: rem.end_row,
            direction: MoveDirection::MovedTo,
            peer_file_index: add.file_index,
            peer_path: files[add.file_index].path.clone(),
            peer_line: add.anchor_line,
            line_count,
        });
        per_file[add.file_index].push(MovedSpan {
            start_row: add.start_row,
            end_row: add.end_row,
            direction: MoveDirection::MovedFrom,
            peer_file_index: rem.file_index,
            peer_path: files[rem.file_index].path.clone(),
            peer_line: rem.anchor_line,
            line_count,
        });
    }

    for spans in &mut per_file {
        spans.sort_by_key(|s| s.start_row);
    }
    per_file
}

fn collect_contiguous_blocks(
    file_index: usize,
    file: &DiffFile,
    target_kind: RowKind,
    out: &mut Vec<RawBlock>,
) {
    let mut idx = 0;
    while idx < file.rows.len() {
        if file.rows[idx].kind != target_kind {
            idx += 1;
            continue;
        }
        let start = idx;
        while idx < file.rows.len() && file.rows[idx].kind == target_kind {
            idx += 1;
        }
        let end = idx;
        let norm_lines: Vec<String> =
            file.rows[start..end].iter().map(|r| r.text.trim().to_owned()).collect();
        let nonblank_count = norm_lines.iter().filter(|l| !l.is_empty()).count();
        if nonblank_count >= MIN_MOVE_NONBLANK_LINES {
            let anchor_line = match target_kind {
                RowKind::Removed => file.rows[start].old_line,
                RowKind::Added => file.rows[start].new_line,
                _ => None,
            };
            out.push(RawBlock {
                file_index,
                start_row: start,
                end_row: end,
                norm_lines,
                nonblank_count,
                anchor_line,
            });
        }
    }
}

fn detect_attention_cues(
    files: &[DiffFile],
    mechanical: &[Option<MechanicalKind>],
) -> Vec<AttentionCue> {
    struct Rule {
        title: &'static str,
        prompt: &'static str,
        path_tokens: &'static [&'static str],
        content_tokens: &'static [&'static str],
    }

    const RULES: &[Rule] = &[
        Rule {
            title: "Auth & permissions",
            prompt: "Verify authorization boundaries, missing checks, and fail-closed defaults.",
            path_tokens: &["auth", "oauth", "jwt", "rbac", "permission", "acl", "session"],
            content_tokens: &["authorize", "is_admin", "check_permission", "verify_token"],
        },
        Rule {
            title: "Secrets & credentials",
            prompt: "Check that secrets cannot leak into logs, URLs, error messages, or child args.",
            path_tokens: &["secret", "keychain", "credential", "crypto", "tls"],
            content_tokens: &["API_KEY", "SECRET", "password", "hmac", "decrypt"],
        },
        Rule {
            title: "Schema & migrations",
            prompt: "Check backwards compatibility, lock duration, and whether rollback is safe.",
            path_tokens: &["migration", "migrations/", "schema.sql", "schema.prisma"],
            content_tokens: &["ALTER TABLE", "DROP TABLE", "DROP COLUMN", "CREATE INDEX"],
        },
        Rule {
            title: "Process & unsafe execution",
            prompt: "Verify untrusted input cannot reach shell arguments, paths, or unsafe blocks.",
            path_tokens: &[],
            content_tokens: &[
                "Command::new",
                "sh -c",
                "dangerouslySetInnerHTML",
                "unsafe {",
                "child_process",
            ],
        },
        Rule {
            title: "Concurrency & locking",
            prompt: "Check lock ordering, race windows, and cancellation/re-entrancy edge cases.",
            path_tokens: &[],
            content_tokens: &[
                "Mutex::new",
                "RwLock::new",
                "Ordering::",
                "tokio::spawn",
                "std::thread::spawn",
            ],
        },
    ];

    let mut cues = Vec::new();
    for rule in RULES {
        let mut matched_files = Vec::new();
        for (idx, file) in files.iter().enumerate() {
            if file.binary || mechanical[idx].is_some() {
                continue;
            }
            let lower_path = file.path.to_ascii_lowercase();
            let path_hit = rule.path_tokens.iter().any(|tok| lower_path.contains(tok));
            let content_hit = !path_hit
                && file.rows.iter().any(|row| {
                    matches!(row.kind, RowKind::Added | RowKind::Removed)
                        && rule.content_tokens.iter().any(|tok| row.text.contains(tok))
                });
            if path_hit || content_hit {
                matched_files.push(file.path.clone());
            }
        }
        if !matched_files.is_empty() {
            cues.push(AttentionCue {
                title: rule.title,
                prompt: rule.prompt,
                files: matched_files,
            });
            // Cap at 2 targeted cues so reviewers never suffer checklist fatigue.
            if cues.len() >= 2 {
                break;
            }
        }
    }
    cues
}

/// Git-derived familiarity & ownership for one file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileFamiliarity {
    /// How many commits the current reviewer authored on this file in the last year.
    pub reviewer_commits: usize,
    /// True when the reviewer has touched this file at least once recently.
    pub familiar: bool,
    /// Up to 2 recent committers (excluding bots and the reviewer) to ask about this file.
    pub owners: Vec<String>,
}

/// PR-wide familiarity & ownership computed from local git history.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RepoFamiliarity {
    pub by_path: HashMap<String, FileFamiliarity>,
    /// Number of changed files with zero recent commits by the reviewer.
    pub unfamiliar_count: usize,
    /// Top 3 people to ask across all changed files in this PR.
    pub who_to_ask: Vec<String>,
}

fn is_bot_author(email: &str, name: &str) -> bool {
    let e = email.to_ascii_lowercase();
    let n = name.to_ascii_lowercase();
    e.contains("[bot]")
        || e.contains("noreply@anthropic")
        || e.contains("dependabot")
        || e.contains("renovate")
        || n.ends_with("[bot]")
        || n == "claude"
        || n == "github-actions"
}

/// Parse `git log --format=COMMIT:%ae|%an --name-only` into per-file familiarity
/// and "who to ask" owners.
pub fn parse_git_familiarity(
    log_output: &str,
    reviewer_email: &str,
    reviewer_name: &str,
    changed_paths: &[String],
) -> RepoFamiliarity {
    let reviewer_email = reviewer_email.trim().to_ascii_lowercase();
    let reviewer_name = reviewer_name.trim().to_ascii_lowercase();
    let wanted: HashSet<&str> = changed_paths.iter().map(String::as_str).collect();

    let mut reviewer_counts: HashMap<String, usize> = HashMap::new();
    let mut file_authors: HashMap<String, HashMap<String, usize>> = HashMap::new();
    let mut global_authors: HashMap<String, usize> = HashMap::new();

    let mut current_author: Option<(String, String)> = None;
    for line in log_output.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("COMMIT:") {
            let (email, name) = rest.split_once('|').unwrap_or((rest, ""));
            current_author = Some((email.trim().to_owned(), name.trim().to_owned()));
            continue;
        }
        if !wanted.contains(line) {
            continue;
        }
        let Some((email, name)) = &current_author else {
            continue;
        };
        let is_reviewer = (!reviewer_email.is_empty()
            && email.eq_ignore_ascii_case(&reviewer_email))
            || (!reviewer_name.is_empty() && name.eq_ignore_ascii_case(&reviewer_name));
        if is_reviewer {
            *reviewer_counts.entry(line.to_owned()).or_default() += 1;
        } else if !name.is_empty() && !is_bot_author(email, name) {
            *file_authors.entry(line.to_owned()).or_default().entry(name.clone()).or_default() += 1;
            *global_authors.entry(name.clone()).or_default() += 1;
        }
    }

    let top_n = |counts: &HashMap<String, usize>, limit: usize| -> Vec<String> {
        let mut entries: Vec<(&String, &usize)> = counts.iter().collect();
        entries.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        entries.into_iter().take(limit).map(|(name, _)| name.clone()).collect()
    };

    let mut by_path = HashMap::with_capacity(changed_paths.len());
    let mut unfamiliar_count = 0usize;
    for path in changed_paths {
        let reviewer_commits = reviewer_counts.get(path).copied().unwrap_or(0);
        let familiar = reviewer_commits > 0;
        if !familiar {
            unfamiliar_count += 1;
        }
        let owners = file_authors.get(path).map(|m| top_n(m, 2)).unwrap_or_default();
        by_path.insert(path.clone(), FileFamiliarity { reviewer_commits, familiar, owners });
    }

    RepoFamiliarity { by_path, unfamiliar_count, who_to_ask: top_n(&global_authors, 3) }
}

/// Query local git history (bounded to last 1 year, 500 commits) in one fast command.
pub fn fetch_git_familiarity(
    tools: &Tools,
    repo_path: &Path,
    changed_paths: &[String],
) -> Option<RepoFamiliarity> {
    if changed_paths.is_empty() {
        return None;
    }
    let email = run(&tools.git, &["config", "user.email"], repo_path).unwrap_or_default();
    let name = run(&tools.git, &["config", "user.name"], repo_path).unwrap_or_default();

    let mut args: Vec<&str> = vec![
        "log",
        "--since=1 year ago",
        "-n",
        "500",
        "--format=COMMIT:%ae|%an",
        "--name-only",
        "--",
    ];
    // Cap path args so huge PRs never exceed OS argv limits.
    for path in changed_paths.iter().take(200) {
        args.push(path.as_str());
    }
    let output = run(&tools.git, &args, repo_path).ok()?;
    Some(parse_git_familiarity(&output, &email, &name, changed_paths))
}

/// Read a file's contents at `commit_oid` from a local git repository, or from
/// `worktree_path` when `commit_oid` is unavailable locally.
pub fn read_local_file_at_head(
    tools: &Tools,
    repo_path: &Path,
    worktree_path: Option<&Path>,
    commit_oid: &str,
    rel_path: &str,
) -> Option<String> {
    if !commit_oid.is_empty() {
        let spec = format!("{commit_oid}:{rel_path}");
        if let Ok(output) = tools.git.output(&["show", &spec], repo_path)
            && output.code == 0
        {
            return Some(output.stdout);
        }
    }
    if let Some(worktree) = worktree_path {
        let candidate = worktree.join(rel_path);
        // Reject path traversal outside worktree.
        if let (Ok(root), Ok(real)) = (worktree.canonicalize(), candidate.canonicalize())
            && real.starts_with(&root)
        {
            return std::fs::read_to_string(real).ok();
        }
    }
    None
}

/// Expand a patch-only [`DiffFile`] with all surrounding unchanged lines from
/// the full new-side file text so reviewers can inspect full surrounding context.
pub fn expand_diff_with_full_context(file: &DiffFile, full_new_text: &str) -> Vec<Row> {
    if file.binary || file.rows.is_empty() {
        return file.rows.clone();
    }
    let new_lines: Vec<&str> = full_new_text.lines().collect();
    if new_lines.is_empty() {
        return file.rows.clone();
    }

    let mut expanded = Vec::with_capacity(new_lines.len() + file.deletions);
    let mut cur_new: usize = 1;
    let mut cur_old: usize = 1;

    let emit_context_up_to =
        |expanded: &mut Vec<Row>, cur_new: &mut usize, cur_old: &mut usize, target_new: usize| {
            while *cur_new < target_new && *cur_new <= new_lines.len() {
                expanded.push(Row {
                    kind: RowKind::Context,
                    old_line: Some(*cur_old),
                    new_line: Some(*cur_new),
                    text: new_lines[*cur_new - 1].to_owned(),
                    marks: Vec::new(),
                });
                *cur_new += 1;
                *cur_old += 1;
            }
        };

    for row in &file.rows {
        if row.kind == RowKind::Gap {
            continue;
        }
        match row.kind {
            RowKind::Context => {
                if let Some(target_new) = row.new_line {
                    emit_context_up_to(&mut expanded, &mut cur_new, &mut cur_old, target_new);
                    if cur_new == target_new {
                        expanded.push(row.clone());
                        cur_new += 1;
                        cur_old = row.old_line.map_or(cur_old + 1, |o| o + 1);
                    }
                }
            }
            RowKind::Added => {
                if let Some(target_new) = row.new_line {
                    emit_context_up_to(&mut expanded, &mut cur_new, &mut cur_old, target_new);
                    expanded.push(row.clone());
                    cur_new = target_new + 1;
                }
            }
            RowKind::Removed => {
                if let Some(old_line) = row.old_line {
                    // Catch up any context before a deletion-only hunk using old_line delta.
                    if old_line > cur_old {
                        let gap = old_line - cur_old;
                        let target_new = cur_new.saturating_add(gap);
                        emit_context_up_to(&mut expanded, &mut cur_new, &mut cur_old, target_new);
                    }
                    expanded.push(row.clone());
                    cur_old = old_line + 1;
                } else {
                    expanded.push(row.clone());
                }
            }
            RowKind::Gap => {}
        }
    }

    emit_context_up_to(&mut expanded, &mut cur_new, &mut cur_old, new_lines.len() + 1);
    expanded
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pr::unified_diff::parse_unified_diff_raw;

    #[test]
    fn mechanical_files_are_classified_deterministically() {
        let diff = "\
diff --git a/Cargo.lock b/Cargo.lock
--- a/Cargo.lock
+++ b/Cargo.lock
@@ -1,2 +1,3 @@
 version = 3
+name = \"foo\"
diff --git a/src/old.rs b/src/new.rs
similarity index 100%
rename from src/old.rs
rename to src/new.rs
diff --git a/src/fmt.rs b/src/fmt.rs
--- a/src/fmt.rs
+++ b/src/fmt.rs
@@ -1,2 +1,2 @@
-fn   a( x: i32 ) {}
+fn a(x: i32) {}
diff --git a/src/logic.rs b/src/logic.rs
--- a/src/logic.rs
+++ b/src/logic.rs
@@ -1,2 +1,3 @@
 fn run() {
+    check_auth();
 }
";
        let files = parse_unified_diff_raw(diff);
        let sigs = analyze_diff(&files);
        assert_eq!(sigs.mechanical[0], Some(MechanicalKind::Lockfile));
        assert_eq!(sigs.mechanical[1], Some(MechanicalKind::PureRename));
        assert_eq!(sigs.mechanical[2], Some(MechanicalKind::WhitespaceOnly));
        assert_eq!(sigs.mechanical[3], None);
        assert_eq!(sigs.stats.logic_lines_to_read, 1);
        assert_eq!(sigs.stats.total_changed_lines, 4);
    }

    #[test]
    fn pure_moves_fold_while_edited_blocks_stay_unfolded() {
        let diff = "\
diff --git a/src/a.rs b/src/a.rs
--- a/src/a.rs
+++ b/src/a.rs
@@ -1,6 +1,2 @@
 fn keep() {}
-fn moved_helper(x: i32) -> i32 {
-    let y = x + 1;
-    let z = y * 2;
-    z
-}
 // end
diff --git a/src/b.rs b/src/b.rs
--- a/src/b.rs
+++ b/src/b.rs
@@ -10,2 +10,7 @@
 // dest
+    fn moved_helper(x: i32) -> i32 {
+        let y = x + 1;
+        let z = y * 2;
+        z
+    }
 // after
";
        let files = parse_unified_diff_raw(diff);
        let sigs = analyze_diff(&files);
        assert_eq!(sigs.moved_spans[0].len(), 1);
        assert_eq!(sigs.moved_spans[0][0].direction, MoveDirection::MovedTo);
        assert_eq!(sigs.moved_spans[0][0].peer_path, "src/b.rs");
        assert_eq!(sigs.moved_spans[0][0].peer_line, Some(11));
        assert_eq!(sigs.moved_spans[0][0].line_count, 5);

        assert_eq!(sigs.moved_spans[1].len(), 1);
        assert_eq!(sigs.moved_spans[1][0].direction, MoveDirection::MovedFrom);
        assert_eq!(sigs.moved_spans[1][0].peer_path, "src/a.rs");
        assert_eq!(sigs.stats.pure_moved_lines, 10);
        assert_eq!(sigs.stats.logic_lines_to_read, 0);

        // If one line inside the moved function is edited, it must NOT fold!
        let edited_diff = diff.replace("let z = y * 2;\n+        z", "let z = y * 3;\n+        z");
        let edited_files = parse_unified_diff_raw(&edited_diff);
        let edited_sigs = analyze_diff(&edited_files);
        assert!(edited_sigs.moved_spans[0].is_empty());
        assert!(edited_sigs.moved_spans[1].is_empty());
        assert_eq!(edited_sigs.stats.logic_lines_to_read, 10);
    }

    #[test]
    fn sensitive_surface_cues_trigger_and_cap_at_two() {
        let diff = "\
diff --git a/src/auth/token.rs b/src/auth/token.rs
--- a/src/auth/token.rs
+++ b/src/auth/token.rs
@@ -1,2 +1,3 @@
 fn verify() {
+    Command::new(\"sh\");
 }
diff --git a/migrations/001.sql b/migrations/001.sql
--- a/migrations/001.sql
+++ b/migrations/001.sql
@@ -1 +1,2 @@
+ALTER TABLE users DROP COLUMN legacy;
";
        let files = parse_unified_diff_raw(diff);
        let sigs = analyze_diff(&files);
        assert_eq!(sigs.attention_cues.len(), 2);
        assert_eq!(sigs.attention_cues[0].title, "Auth & permissions");
        assert_eq!(sigs.attention_cues[1].title, "Schema & migrations");
    }

    #[test]
    fn git_familiarity_identifies_unfamiliar_files_and_owners() {
        let log = "\
COMMIT:alice@corp.com|Alice
src/a.rs
src/b.rs

COMMIT:me@corp.com|Matt
src/a.rs

COMMIT:bob@corp.com|Bob
src/b.rs

COMMIT:dependabot[bot]@users.noreply.github.com|dependabot[bot]
src/b.rs
";
        let paths = vec!["src/a.rs".into(), "src/b.rs".into(), "src/new.rs".into()];
        let fam = parse_git_familiarity(log, "me@corp.com", "Matt", &paths);
        assert!(fam.by_path["src/a.rs"].familiar);
        assert!(!fam.by_path["src/b.rs"].familiar);
        assert!(!fam.by_path["src/new.rs"].familiar);
        assert_eq!(fam.unfamiliar_count, 2);
        assert_eq!(fam.by_path["src/b.rs"].owners, vec!["Alice", "Bob"]);
        assert_eq!(fam.who_to_ask, vec!["Alice", "Bob"]);
    }

    #[test]
    fn full_context_expansion_inserts_unchanged_lines_around_hunks() {
        let diff = "\
diff --git a/src/a.rs b/src/a.rs
--- a/src/a.rs
+++ b/src/a.rs
@@ -3,3 +3,3 @@
 line3
-old4
+new4
 line5
";
        let files = parse_unified_diff_raw(diff);
        let full_new = "line1\nline2\nline3\nnew4\nline5\nline6\n";
        let rows = expand_diff_with_full_context(&files[0], full_new);
        let texts: Vec<(RowKind, &str)> = rows.iter().map(|r| (r.kind, r.text.as_str())).collect();
        assert_eq!(
            texts,
            vec![
                (RowKind::Context, "line1"),
                (RowKind::Context, "line2"),
                (RowKind::Context, "line3"),
                (RowKind::Removed, "old4"),
                (RowKind::Added, "new4"),
                (RowKind::Context, "line5"),
                (RowKind::Context, "line6"),
            ]
        );
    }

    #[test]
    fn diff_breakdown_splits_implementation_tests_docs_generated_and_total() {
        let diff = "\
diff --git a/src/auth.rs b/src/auth.rs
--- a/src/auth.rs
+++ b/src/auth.rs
@@ -1,2 +1,4 @@
 fn a() {}
-let old = 1;
+let new_a = 1;
+let new_b = 2;
+let new_c = 3;
diff --git a/src/auth/tests.rs b/src/auth/tests.rs
--- a/src/auth/tests.rs
+++ b/src/auth/tests.rs
@@ -1 +1,3 @@
 fn t0() {}
+fn t1() {}
+fn t2() {}
diff --git a/docs/guide.md b/docs/guide.md
--- a/docs/guide.md
+++ b/docs/guide.md
@@ -1 +1,2 @@
 # Auth
+Added details
diff --git a/Cargo.lock b/Cargo.lock
--- a/Cargo.lock
+++ b/Cargo.lock
@@ -1,2 +1,2 @@
-v = 1
+v = 2
";
        let files = parse_unified_diff_raw(diff);
        let signals = analyze_diff(&files);
        assert_eq!(
            signals.categories,
            vec![
                FileCategory::Implementation,
                FileCategory::Tests,
                FileCategory::Documentation,
                FileCategory::Generated,
            ]
        );
        let b = signals.breakdown;
        assert_eq!(b.implementation, CategoryDiffCount { files: 1, additions: 3, deletions: 1 });
        assert_eq!(b.tests, CategoryDiffCount { files: 1, additions: 2, deletions: 0 });
        assert_eq!(b.documentation, CategoryDiffCount { files: 1, additions: 1, deletions: 0 });
        assert_eq!(b.generated, CategoryDiffCount { files: 1, additions: 1, deletions: 1 });
        assert_eq!(b.total, CategoryDiffCount { files: 4, additions: 7, deletions: 2 });
        assert_eq!(
            b.implementation.total_lines()
                + b.tests.total_lines()
                + b.documentation.total_lines()
                + b.generated.total_lines(),
            b.total.total_lines()
        );
    }

    #[test]
    fn classifies_compiled_bundles_sourcemaps_and_lockfiles_as_generated_without_flagging_build_dirs()
     {
        let diff = "\
diff --git a/npm-shrinkwrap.json b/npm-shrinkwrap.json
new file mode 100644
--- /dev/null
+++ b/npm-shrinkwrap.json
@@ -0,0 +1,2 @@
+{
+}
diff --git a/static/app.bundle.js b/static/app.bundle.js
new file mode 100644
--- /dev/null
+++ b/static/app.bundle.js
@@ -0,0 +1 @@
+console.log(1);
diff --git a/static/app.js.map b/static/app.js.map
new file mode 100644
--- /dev/null
+++ b/static/app.js.map
@@ -0,0 +1 @@
+{}
diff --git a/api.generated.v2/client.ts b/api.generated.v2/client.ts
new file mode 100644
--- /dev/null
+++ b/api.generated.v2/client.ts
@@ -0,0 +1 @@
+export const client = 1;
diff --git a/assets/triangle.obj b/assets/triangle.obj
new file mode 100644
--- /dev/null
+++ b/assets/triangle.obj
@@ -0,0 +1 @@
+v 1 0 0
diff --git a/src/build/scheduler.rs b/src/build/scheduler.rs
new file mode 100644
--- /dev/null
+++ b/src/build/scheduler.rs
@@ -0,0 +1 @@
+pub fn schedule() {}
";
        let files = parse_unified_diff_raw(diff);
        let signals = analyze_diff(&files);
        assert_eq!(
            signals.categories,
            vec![
                FileCategory::Generated,
                FileCategory::Generated,
                FileCategory::Generated,
                FileCategory::Generated,
                FileCategory::Implementation,
                FileCategory::Implementation,
            ]
        );
        assert_eq!(signals.breakdown.implementation.files, 2);
        assert_eq!(signals.breakdown.generated.files, 4);
    }
}
