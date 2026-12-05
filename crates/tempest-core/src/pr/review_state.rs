//! Persistent per-PR review progress, content-hashed hunk interdiffs,
//! and local-only beta telemetry for Code Review.
//!
//! Everything here touches disk directly and blocks; callers run it on
//! a background executor.

use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::review::PendingReviewComment;
use super::unified_diff::DiffFile;
use crate::config::{Paths, write_atomic};
use crate::diff::RowKind;

const SCHEMA_VERSION: u32 = 1;

/// One hunk in a [`DiffFile`] with a stable content hash that ignores
/// line-number shifts so no-op rebases do not invalidate viewed marks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HunkDigest {
    /// Index of the hunk within its file (0-based).
    pub index: usize,
    /// Row index in `DiffFile::rows` where this hunk begins (typically the `@@` Gap row).
    pub start_row: usize,
    /// Exclusive end row index in `DiffFile::rows`.
    pub end_row: usize,
    /// First 16 hex chars of SHA-256 over file path + changed lines.
    pub content_hash: String,
}

/// Content hashes for one file in a diff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDigest {
    pub path: String,
    pub hunks: Vec<HunkDigest>,
    /// Fallback hash used when a file has zero hunks (binary, pure rename, mode change).
    pub file_hash: String,
}

impl FileDigest {
    /// All hashes that represent this file's reviewable units.
    pub fn unit_hashes(&self) -> Vec<&str> {
        if self.hunks.is_empty() {
            vec![self.file_hash.as_str()]
        } else {
            self.hunks.iter().map(|h| h.content_hash.as_str()).collect()
        }
    }
}

fn short_sha256(hasher: Sha256) -> String {
    let bytes = hasher.finalize();
    // 16 hex chars (64 bits) is plenty to avoid collisions within a PR while keeping JSON tidy.
    let mut out = String::with_capacity(16);
    for b in &bytes[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Compute stable content digests for every hunk in `file`.
///
/// Each hunk hash includes the file path and the sequence of added/removed
/// line contents, deliberately ignoring hunk header line numbers so rebasing
/// onto a newer base without editing the hunk keeps the same hash.
pub fn digest_file(file: &DiffFile) -> FileDigest {
    let mut hunks = Vec::new();
    let mut current_start: Option<usize> = None;

    let flush_hunk = |hunks: &mut Vec<HunkDigest>, start: usize, end: usize, file: &DiffFile| {
        let mut hasher = Sha256::new();
        hasher.update(b"hunk\0");
        hasher.update(file.path.as_bytes());
        hasher.update(b"\0");
        let mut has_delta = false;
        for row in &file.rows[start..end] {
            match row.kind {
                RowKind::Added => {
                    hasher.update(b"+");
                    hasher.update(row.text.as_bytes());
                    hasher.update(b"\n");
                    has_delta = true;
                }
                RowKind::Removed => {
                    hasher.update(b"-");
                    hasher.update(row.text.as_bytes());
                    hasher.update(b"\n");
                    has_delta = true;
                }
                RowKind::Context | RowKind::Gap => {}
            }
        }
        if !has_delta {
            // Edge case: hunk with no +/- lines (e.g. only Gap/Context).
            for row in &file.rows[start..end] {
                hasher.update(row.text.as_bytes());
                hasher.update(b"\n");
            }
        }
        let index = hunks.len();
        hunks.push(HunkDigest {
            index,
            start_row: start,
            end_row: end,
            content_hash: short_sha256(hasher),
        });
    };

    for (idx, row) in file.rows.iter().enumerate() {
        if row.kind == RowKind::Gap && row.text.starts_with("@@") {
            if let Some(start) = current_start.replace(idx) {
                flush_hunk(&mut hunks, start, idx, file);
            }
        } else if current_start.is_none() {
            current_start = Some(idx);
        }
    }
    if let Some(start) = current_start {
        flush_hunk(&mut hunks, start, file.rows.len(), file);
    }

    let mut file_hasher = Sha256::new();
    file_hasher.update(b"file\0");
    file_hasher.update(file.path.as_bytes());
    file_hasher.update(b"\0");
    if let Some(old) = &file.old_path {
        file_hasher.update(old.as_bytes());
    }
    file_hasher.update(b"\0");
    file_hasher.update(format!("{:?}:{}", file.status, file.binary).as_bytes());
    for hunk in &hunks {
        file_hasher.update(b"\0");
        file_hasher.update(hunk.content_hash.as_bytes());
    }

    FileDigest { path: file.path.clone(), hunks, file_hash: short_sha256(file_hasher) }
}

/// Persisted review state for one pull request.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrReviewState {
    pub schema_version: u32,
    pub owner: String,
    pub repo: String,
    pub number: u64,
    /// The head commit SHA from the reviewer's last acknowledged snapshot.
    pub last_seen_head_oid: Option<String>,
    /// All hunk/file content hashes present at `last_seen_head_oid`.
    #[serde(default)]
    pub last_seen_hunks: HashSet<String>,
    /// Hunk/file content hashes the reviewer explicitly marked as viewed.
    #[serde(default)]
    pub viewed_hunks: HashSet<String>,
    /// Epoch milliseconds of the last update.
    pub updated_at_ms: u64,
    /// Answers from in-place Ask that the reviewer chose to keep beside the code.
    #[serde(default)]
    pub pinned_notes: Vec<PinnedNote>,
    /// Draft inline review comments queued for atomic submission with the review.
    #[serde(default)]
    pub pending_comments: Vec<PendingReviewComment>,
}

/// One question asked about a selection in the diff and the answer the
/// reviewer pinned there. `hunk_hash` ties it to the hunk's content, so a
/// later push that rewrites the hunk can show the note as possibly stale.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PinnedNote {
    pub id: String,
    pub path: String,
    pub line: Option<usize>,
    pub hunk_hash: Option<String>,
    pub question: String,
    pub answer: String,
    pub created_at_ms: u64,
}

/// How one file stands relative to the reviewer's viewed marks and last visit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileReviewStatus {
    /// Every reviewable unit in this file is marked viewed.
    Viewed,
    /// At least one hunk has content that was not present at `last_seen_head_oid`
    /// (and the head commit moved since then).
    ChangedSinceLastLook,
    /// Some hunks are viewed and some are unviewed (not necessarily newly pushed).
    PartiallyViewed,
    /// Not viewed yet.
    Unviewed,
}

/// Interdiff summary across all files of a PR at the current `head_oid`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InterdiffSummary {
    /// True when the PR had an earlier `last_seen_head_oid` that differs from `current_head_oid`.
    pub head_moved: bool,
    /// Number of files containing at least one hunk hash absent from `last_seen_hunks`.
    pub changed_files: usize,
    /// Number of files whose hunk hashes are all unchanged since last visit.
    pub unchanged_files: usize,
    /// Number of files completely viewed at the current head.
    pub viewed_files: usize,
    /// Per-file status aligned with the input `digests` slice.
    pub file_statuses: Vec<FileReviewStatus>,
}

impl PrReviewState {
    pub fn new(owner: &str, repo: &str, number: u64) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            owner: owner.to_owned(),
            repo: repo.to_owned(),
            number,
            last_seen_head_oid: None,
            last_seen_hunks: HashSet::new(),
            viewed_hunks: HashSet::new(),
            updated_at_ms: 0,
            pinned_notes: Vec::new(),
            pending_comments: Vec::new(),
        }
    }

    /// Pin an answer beside the code it is about, returning the new note's id.
    pub fn add_pinned_note(
        &mut self,
        path: &str,
        line: Option<usize>,
        hunk_hash: Option<String>,
        question: &str,
        answer: &str,
        now_ms: u64,
    ) -> String {
        let id = uuid::Uuid::new_v4().to_string();
        self.pinned_notes.push(PinnedNote {
            id: id.clone(),
            path: path.to_owned(),
            line,
            hunk_hash,
            question: question.to_owned(),
            answer: answer.to_owned(),
            created_at_ms: now_ms,
        });
        self.updated_at_ms = now_ms;
        id
    }

    /// Unpin a note. `false` when no note has that id.
    pub fn remove_pinned_note(&mut self, id: &str, now_ms: u64) -> bool {
        let before = self.pinned_notes.len();
        self.pinned_notes.retain(|note| note.id != id);
        let removed = self.pinned_notes.len() != before;
        if removed {
            self.updated_at_ms = now_ms;
        }
        removed
    }

    /// Queue a draft inline review comment for atomic submission.
    pub fn add_pending_comment(&mut self, comment: PendingReviewComment, now_ms: u64) {
        self.pending_comments.push(comment);
        self.updated_at_ms = now_ms;
    }

    /// Remove a queued draft inline review comment by id.
    pub fn remove_pending_comment(&mut self, id: &str, now_ms: u64) -> bool {
        let before = self.pending_comments.len();
        self.pending_comments.retain(|c| c.id != id);
        let removed = self.pending_comments.len() != before;
        if removed {
            self.updated_at_ms = now_ms;
        }
        removed
    }

    /// Remove only the queued draft inline review comments whose ids are in `ids`
    /// (e.g. after submitting a snapshot of pending comments while newer ones may
    /// have been queued in the meantime). Returns how many comments were removed.
    pub fn remove_pending_comments(&mut self, ids: &HashSet<String>, now_ms: u64) -> usize {
        if ids.is_empty() {
            return 0;
        }
        let before = self.pending_comments.len();
        self.pending_comments.retain(|c| !ids.contains(&c.id));
        let removed = before - self.pending_comments.len();
        if removed > 0 {
            self.updated_at_ms = now_ms;
        }
        removed
    }

    /// Clear all queued draft inline review comments (e.g. when discarding drafts).
    pub fn clear_pending_comments(&mut self, now_ms: u64) {
        if !self.pending_comments.is_empty() {
            self.pending_comments.clear();
            self.updated_at_ms = now_ms;
        }
    }

    /// Queued draft comments targeting `path`, in insertion order.
    pub fn pending_comments_for_file(&self, path: &str) -> Vec<&PendingReviewComment> {
        self.pending_comments.iter().filter(|c| c.path == path).collect()
    }

    /// The notes pinned in one file, in line order (file-level notes first).
    pub fn pinned_notes_for_file(&self, path: &str) -> Vec<&PinnedNote> {
        let mut notes: Vec<&PinnedNote> =
            self.pinned_notes.iter().filter(|note| note.path == path).collect();
        notes.sort_by_key(|note| (note.line, note.created_at_ms));
        notes
    }

    /// True when every reviewable unit of `digest` is marked viewed.
    pub fn is_file_viewed(&self, digest: &FileDigest) -> bool {
        let units = digest.unit_hashes();
        !units.is_empty() && units.iter().all(|h| self.viewed_hunks.contains(*h))
    }

    /// True when a specific hunk/unit hash was absent from `last_seen_hunks`
    /// after `head_oid` moved.
    pub fn is_unit_changed_since_last_look(&self, current_head_oid: &str, hash: &str) -> bool {
        match self.last_seen_head_oid.as_deref() {
            Some(prev)
                if !prev.is_empty() && !current_head_oid.is_empty() && prev != current_head_oid =>
            {
                !self.last_seen_hunks.contains(hash)
            }
            _ => false,
        }
    }

    /// Mark every reviewable unit of `digest` viewed or unviewed.
    pub fn set_file_viewed(&mut self, digest: &FileDigest, viewed: bool, now_ms: u64) {
        for hash in digest.unit_hashes() {
            if viewed {
                self.viewed_hunks.insert(hash.to_owned());
            } else {
                self.viewed_hunks.remove(hash);
            }
        }
        self.updated_at_ms = now_ms;
    }

    /// Toggle viewed state for `digest` and return the new viewed value.
    pub fn toggle_file_viewed(&mut self, digest: &FileDigest, now_ms: u64) -> bool {
        let next = !self.is_file_viewed(digest);
        self.set_file_viewed(digest, next, now_ms);
        next
    }

    /// Compute the interdiff summary for the current diff snapshot.
    ///
    /// If this is the reviewer's very first visit (`last_seen_head_oid` is `None`),
    /// initializes `last_seen_head_oid` and `last_seen_hunks` to the current snapshot
    /// (returning `true` so callers know to persist). When `head_oid` has moved since
    /// the last visit, `last_seen_*` is intentionally preserved until the reviewer
    /// calls [`Self::acknowledge_head`] so "Changed since last look" markers remain
    /// visible throughout the review pass.
    pub fn evaluate_interdiff(
        &mut self,
        current_head_oid: &str,
        digests: &[FileDigest],
        now_ms: u64,
    ) -> (InterdiffSummary, bool) {
        let mut mutated = false;
        if self.last_seen_head_oid.is_none() && !current_head_oid.is_empty() {
            self.acknowledge_head(current_head_oid, digests, now_ms);
            mutated = true;
        }

        let head_moved = self.last_seen_head_oid.as_deref().is_some_and(|prev| {
            !prev.is_empty() && !current_head_oid.is_empty() && prev != current_head_oid
        });

        let mut summary = InterdiffSummary {
            head_moved,
            file_statuses: Vec::with_capacity(digests.len()),
            ..Default::default()
        };

        for digest in digests {
            let units = digest.unit_hashes();
            let viewed_count = units.iter().filter(|h| self.viewed_hunks.contains(**h)).count();
            let all_viewed = !units.is_empty() && viewed_count == units.len();
            let any_changed =
                head_moved && units.iter().any(|h| !self.last_seen_hunks.contains(*h));

            if any_changed {
                summary.changed_files += 1;
            } else if head_moved {
                summary.unchanged_files += 1;
            }

            let status = if all_viewed {
                summary.viewed_files += 1;
                FileReviewStatus::Viewed
            } else if any_changed {
                FileReviewStatus::ChangedSinceLastLook
            } else if viewed_count > 0 {
                FileReviewStatus::PartiallyViewed
            } else {
                FileReviewStatus::Unviewed
            };
            summary.file_statuses.push(status);
        }

        // A pure rebase changes head_oid without changing any hunk content hash:
        // silently advance last_seen_head_oid so no-op rebases stay quiet.
        if head_moved && summary.changed_files == 0 && !current_head_oid.is_empty() {
            self.last_seen_head_oid = Some(current_head_oid.to_owned());
            self.updated_at_ms = now_ms;
            summary.head_moved = false;
            mutated = true;
        }

        (summary, mutated)
    }

    /// Record the current `head_oid` and all current hunk hashes as the baseline
    /// for future "Since you last looked" comparisons.
    pub fn acknowledge_head(
        &mut self,
        current_head_oid: &str,
        digests: &[FileDigest],
        now_ms: u64,
    ) {
        self.last_seen_head_oid = Some(current_head_oid.to_owned());
        self.last_seen_hunks =
            digests.iter().flat_map(|d| d.unit_hashes().into_iter().map(str::to_owned)).collect();
        self.updated_at_ms = now_ms;
    }
}

pub(super) fn sanitize_part(part: &str) -> String {
    part.chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' })
        .collect()
}

/// Path to the JSON state file for one pull request.
pub fn state_path(paths: &Paths, owner: &str, repo: &str, number: u64) -> PathBuf {
    let name = format!(
        "{}__{}__{number}.json",
        sanitize_part(&owner.to_ascii_lowercase()),
        sanitize_part(&repo.to_ascii_lowercase()),
    );
    paths.review_state_dir().join(name)
}

/// Load persisted state for `(owner, repo, number)`, returning a fresh state
/// when no file exists or the file cannot be parsed.
pub fn load_state(paths: &Paths, owner: &str, repo: &str, number: u64) -> PrReviewState {
    let path = state_path(paths, owner, repo, number);
    let Ok(bytes) = std::fs::read(&path) else {
        return PrReviewState::new(owner, repo, number);
    };
    serde_json::from_slice::<PrReviewState>(&bytes)
        .unwrap_or_else(|_| PrReviewState::new(owner, repo, number))
}

/// Atomically persist `state` under `paths.review_state_dir()`.
pub fn save_state(paths: &Paths, state: &PrReviewState) -> Result<(), String> {
    let path = state_path(paths, &state.owner, &state.repo, state.number);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Could not create review state dir: {e}"))?;
    }
    let json = serde_json::to_vec_pretty(state)
        .map_err(|e| format!("Could not serialize review state: {e}"))?;
    write_atomic(&path, &json).map_err(|e| format!("Could not write review state: {e}"))
}

/// Local-only beta telemetry events appended to `review-telemetry.jsonl`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReviewTelemetryEvent {
    PrOpened {
        pr: String,
        head_oid: String,
        file_count: usize,
        logic_lines: usize,
        total_lines: usize,
        ts_ms: u64,
    },
    FileDwell {
        pr: String,
        path: String,
        duration_ms: u64,
        ts_ms: u64,
    },
    FileViewedToggled {
        pr: String,
        path: String,
        viewed: bool,
        ts_ms: u64,
    },
    InterdiffAcknowledged {
        pr: String,
        changed_files: usize,
        ts_ms: u64,
    },
    EditorOpened {
        pr: String,
        path: String,
        line: Option<usize>,
        ts_ms: u64,
    },
    FeedbackNote {
        pr: String,
        note: String,
        ts_ms: u64,
    },
    /// A verified understanding guide was generated for the PR.
    GuideBuilt {
        pr: String,
        head_oid: String,
        agent: String,
        chapters: usize,
        grounded: usize,
        ungrounded: usize,
        ts_ms: u64,
    },
    /// The reviewer asked about a selection in place.
    InlineAsk {
        pr: String,
        path: String,
        ts_ms: u64,
    },
    /// The reviewer rated one guide block (orientation, chapter, note, ...).
    BlockRated {
        pr: String,
        block_kind: String,
        helpful: bool,
        ts_ms: u64,
    },
    /// The held-back critique or quiz was revealed after the reviewer's own pass.
    PostPassRevealed {
        pr: String,
        section: String,
        ts_ms: u64,
    },
    QuizCompleted {
        pr: String,
        correct: usize,
        total: usize,
        ts_ms: u64,
    },
}

/// Append one telemetry event as a single JSON line to `path`.
/// Errors are non-fatal and returned so callers can log or ignore them.
pub fn append_telemetry_to(path: &Path, event: &ReviewTelemetryEvent) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut line = serde_json::to_string(event).map_err(|e| e.to_string())?;
    line.push('\n');
    let mut file =
        OpenOptions::new().create(true).append(true).open(path).map_err(|e| e.to_string())?;
    file.write_all(line.as_bytes()).map_err(|e| e.to_string())
}

pub fn append_telemetry(paths: &Paths, event: &ReviewTelemetryEvent) -> Result<(), String> {
    append_telemetry_to(&paths.review_telemetry_file(), event)
}

/// Summarize local JSONL telemetry into a pasteable Markdown beta debrief.
///
/// When `redact_names` is true (default for work-machine testing), repository,
/// PR numbers, and file paths are replaced with anonymous labels (`PR-1`, etc.)
/// so the debrief is safe to share outside a corporate environment.
pub fn summarize_telemetry_markdown(path: &Path, redact_names: bool) -> String {
    let Ok(text) = std::fs::read_to_string(path) else {
        return "No Code Review telemetry recorded yet.".to_owned();
    };
    let mut events = Vec::new();
    for line in text.lines() {
        if let Ok(event) = serde_json::from_str::<ReviewTelemetryEvent>(line) {
            events.push(event);
        }
    }
    if events.is_empty() {
        return "No Code Review telemetry recorded yet.".to_owned();
    }

    let mut pr_ids: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    let mut label_for = |pr: &str| -> String {
        if !redact_names {
            return pr.to_owned();
        }
        let next = pr_ids.len() + 1;
        let id = *pr_ids.entry(pr.to_owned()).or_insert(next);
        format!("PR-{id}")
    };

    let mut opened = 0usize;
    let mut total_lines = 0usize;
    let mut logic_lines = 0usize;
    let mut dwell_events = 0usize;
    let mut dwell_ms = 0u64;
    let mut viewed_toggles = 0usize;
    let mut interdiffs_acked = 0usize;
    let mut editor_opens = 0usize;
    let mut notes: Vec<(String, String)> = Vec::new();
    let mut guides_built = 0usize;
    let mut guide_grounded = 0usize;
    let mut guide_ungrounded = 0usize;
    let mut inline_asks = 0usize;
    let mut helpful_ratings = 0usize;
    let mut unhelpful_ratings = 0usize;
    // Block kinds are Tempest's own labels, never repository content.
    let mut ratings_by_kind: std::collections::BTreeMap<String, (usize, usize)> =
        std::collections::BTreeMap::new();
    let mut reveals = 0usize;
    let mut quizzes = 0usize;
    let mut quiz_correct = 0usize;
    let mut quiz_total = 0usize;

    for event in &events {
        match event {
            ReviewTelemetryEvent::PrOpened { pr, logic_lines: l, total_lines: t, .. } => {
                let _ = label_for(pr);
                opened += 1;
                logic_lines += l;
                total_lines += t;
            }
            ReviewTelemetryEvent::FileDwell { pr, duration_ms, .. } => {
                let _ = label_for(pr);
                dwell_events += 1;
                dwell_ms += duration_ms;
            }
            ReviewTelemetryEvent::FileViewedToggled { pr, .. } => {
                let _ = label_for(pr);
                viewed_toggles += 1;
            }
            ReviewTelemetryEvent::InterdiffAcknowledged { pr, .. } => {
                let _ = label_for(pr);
                interdiffs_acked += 1;
            }
            ReviewTelemetryEvent::EditorOpened { pr, .. } => {
                let _ = label_for(pr);
                editor_opens += 1;
            }
            ReviewTelemetryEvent::FeedbackNote { pr, note, .. } => {
                notes.push((label_for(pr), note.clone()));
            }
            ReviewTelemetryEvent::GuideBuilt { pr, grounded, ungrounded, .. } => {
                let _ = label_for(pr);
                guides_built += 1;
                guide_grounded += grounded;
                guide_ungrounded += ungrounded;
            }
            ReviewTelemetryEvent::InlineAsk { pr, .. } => {
                let _ = label_for(pr);
                inline_asks += 1;
            }
            ReviewTelemetryEvent::BlockRated { pr, block_kind, helpful, .. } => {
                let _ = label_for(pr);
                let entry = ratings_by_kind.entry(block_kind.clone()).or_default();
                if *helpful {
                    helpful_ratings += 1;
                    entry.0 += 1;
                } else {
                    unhelpful_ratings += 1;
                    entry.1 += 1;
                }
            }
            ReviewTelemetryEvent::PostPassRevealed { pr, .. } => {
                let _ = label_for(pr);
                reveals += 1;
            }
            ReviewTelemetryEvent::QuizCompleted { pr, correct, total, .. } => {
                let _ = label_for(pr);
                quizzes += 1;
                quiz_correct += correct;
                quiz_total += total;
            }
        }
    }

    let avg_dwell_s =
        if dwell_events > 0 { (dwell_ms as f64 / dwell_events as f64) / 1000.0 } else { 0.0 };
    let reduced_pct = if total_lines > 0 {
        ((total_lines.saturating_sub(logic_lines)) as f64 / total_lines as f64) * 100.0
    } else {
        0.0
    };

    let mut out = String::new();
    out.push_str("# Tempest Code Review Beta Debrief\n\n");
    out.push_str(&format!(
        "- PRs inspected: {opened} ({} distinct)\n\
         - Lines: {logic_lines} logic / {total_lines} total ({reduced_pct:.0}% mechanical or pure-move folded)\n\
         - File dwell: {dwell_events} visits, {:.1}s avg, {:.1}m total\n\
         - Actions: {viewed_toggles} viewed toggles · {interdiffs_acked} interdiffs caught up · {editor_opens} editor jumps\n",
        pr_ids.len().max(if opened > 0 { 1 } else { 0 }),
        avg_dwell_s,
        (dwell_ms as f64) / 60_000.0,
    ));
    if guides_built + inline_asks + helpful_ratings + unhelpful_ratings + reveals + quizzes > 0 {
        let grounded_pct = if guide_grounded + guide_ungrounded > 0 {
            guide_grounded as f64 / (guide_grounded + guide_ungrounded) as f64 * 100.0
        } else {
            0.0
        };
        let quiz_pct =
            if quiz_total > 0 { quiz_correct as f64 / quiz_total as f64 * 100.0 } else { 0.0 };
        out.push_str(&format!(
            "- Guides: {guides_built} built ({guide_grounded} grounded / {guide_ungrounded} ungrounded claims, {grounded_pct:.0}% grounded)\n\
             - Inline asks: {inline_asks}\n\
             - Block ratings: {helpful_ratings} helpful · {unhelpful_ratings} not helpful\n\
             - Post-pass reveals: {reveals}\n\
             - Quizzes: {quizzes} completed, {quiz_correct}/{quiz_total} correct ({quiz_pct:.0}%)\n",
        ));
        if !ratings_by_kind.is_empty() {
            out.push_str("\n## Block ratings\n");
            for (kind, (yes, no)) in &ratings_by_kind {
                out.push_str(&format!("- {kind}: {yes} helpful · {no} not helpful\n"));
            }
        }
    }
    if !notes.is_empty() {
        out.push_str("\n## Notes\n");
        for (pr, note) in notes {
            out.push_str(&format!("- **{pr}:** {note}\n"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pr::unified_diff::parse_unified_diff_raw;

    fn sample_diff_at_line(start: usize, body: &str) -> Vec<DiffFile> {
        let raw = format!(
            "diff --git a/src/lib.rs b/src/lib.rs\n\
             --- a/src/lib.rs\n\
             +++ b/src/lib.rs\n\
             @@ -{start},3 +{start},3 @@ fn work() {{\n\
              keep\n\
             -old\n\
             +{body}\n\
              tail\n"
        );
        parse_unified_diff_raw(&raw)
    }

    #[test]
    fn hunk_hash_survives_pure_rebase_line_shifts_and_detects_real_edits() {
        let before = digest_file(&sample_diff_at_line(10, "new_val")[0]);
        let rebased = digest_file(&sample_diff_at_line(42, "new_val")[0]);
        let edited = digest_file(&sample_diff_at_line(42, "edited_val")[0]);

        assert_eq!(before.hunks.len(), 1);
        assert_eq!(before.hunks[0].content_hash, rebased.hunks[0].content_hash);
        assert_ne!(before.hunks[0].content_hash, edited.hunks[0].content_hash);
    }

    #[test]
    fn interdiff_stays_quiet_on_rebase_and_flags_real_push_changes() {
        let mut state = PrReviewState::new("acme", "app", 7);
        let v1 = vec![digest_file(&sample_diff_at_line(10, "v1")[0])];

        // First visit initializes baseline; nothing flagged as changed.
        let (s1, dirty) = state.evaluate_interdiff("aaaa1111", &v1, 1000);
        assert!(dirty);
        assert!(!s1.head_moved);
        assert_eq!(s1.file_statuses, vec![FileReviewStatus::Unviewed]);

        // Reviewer marks the file viewed.
        assert!(state.toggle_file_viewed(&v1[0], 2000));
        assert!(state.is_file_viewed(&v1[0]));

        // Pure rebase moves head_oid and line numbers, not hunk content: stays Viewed & quiet!
        let rebased = vec![digest_file(&sample_diff_at_line(90, "v1")[0])];
        let (s2, dirty) = state.evaluate_interdiff("bbbb2222", &rebased, 3000);
        assert!(dirty, "no-op rebase silently advances last_seen_head_oid");
        assert!(!s2.head_moved);
        assert_eq!(s2.changed_files, 0);
        assert_eq!(s2.file_statuses, vec![FileReviewStatus::Viewed]);

        // Real push edits hunk content: flagged as ChangedSinceLastLook & no longer Viewed!
        let v2 = vec![digest_file(&sample_diff_at_line(90, "v2")[0])];
        let (s3, dirty) = state.evaluate_interdiff("cccc3333", &v2, 4000);
        assert!(!dirty, "baseline stays until reviewer acknowledges");
        assert!(s3.head_moved);
        assert_eq!(s3.changed_files, 1);
        assert_eq!(s3.file_statuses, vec![FileReviewStatus::ChangedSinceLastLook]);

        // Acknowledge clears the changed banner.
        state.acknowledge_head("cccc3333", &v2, 5000);
        let (s4, _) = state.evaluate_interdiff("cccc3333", &v2, 5000);
        assert!(!s4.head_moved);
        assert_eq!(s4.changed_files, 0);
        assert_eq!(s4.file_statuses, vec![FileReviewStatus::Unviewed]);
    }

    #[test]
    fn state_and_telemetry_round_trip_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let mut state = PrReviewState::new("Owner", "Repo.rs", 42);
        let digests = vec![digest_file(&sample_diff_at_line(1, "hello")[0])];
        state.evaluate_interdiff("deadbeef", &digests, 10);
        state.set_file_viewed(&digests[0], true, 20);
        save_state(&paths, &state).unwrap();

        let loaded = load_state(&paths, "Owner", "Repo.rs", 42);
        assert_eq!(loaded, state);

        append_telemetry(
            &paths,
            &ReviewTelemetryEvent::FileDwell {
                pr: "Owner/Repo.rs#42".into(),
                path: "src/lib.rs".into(),
                duration_ms: 4200,
                ts_ms: 30,
            },
        )
        .unwrap();
        let log = std::fs::read_to_string(paths.review_telemetry_file()).unwrap();
        assert!(log.contains("\"kind\":\"file_dwell\""));
        assert!(log.contains("\"duration_ms\":4200"));

        append_telemetry(
            &paths,
            &ReviewTelemetryEvent::FeedbackNote {
                pr: "SecretCorp/internal-repo#99".into(),
                note: "Pure move folding saved a ton of time".into(),
                ts_ms: 40,
            },
        )
        .unwrap();
        let redacted = summarize_telemetry_markdown(&paths.review_telemetry_file(), true);
        assert!(redacted.contains("Pure move folding saved a ton of time"));
        assert!(redacted.contains("PR-2"));
        assert!(!redacted.contains("SecretCorp"));
        assert!(!redacted.contains("internal-repo"));
    }

    #[test]
    fn pinned_notes_are_kept_per_file_and_survive_old_state_files() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let mut state = PrReviewState::new("acme", "app", 7);
        let later = state.add_pinned_note("src/a.rs", Some(20), None, "Why?", "Because.", 10);
        let early =
            state.add_pinned_note("src/a.rs", Some(3), Some("abcd".into()), "What?", "That.", 11);
        state.add_pinned_note("src/b.rs", None, None, "File?", "Yes.", 12);
        assert_ne!(later, early);
        let lines: Vec<Option<usize>> =
            state.pinned_notes_for_file("src/a.rs").iter().map(|n| n.line).collect();
        assert_eq!(lines, [Some(3), Some(20)]);
        assert_eq!(state.updated_at_ms, 12);

        save_state(&paths, &state).unwrap();
        assert_eq!(load_state(&paths, "acme", "app", 7), state);

        assert!(state.remove_pinned_note(&later, 13));
        assert!(!state.remove_pinned_note(&later, 14));
        assert_eq!(state.updated_at_ms, 13);
        assert_eq!(state.pinned_notes_for_file("src/a.rs").len(), 1);
        assert!(state.pinned_notes_for_file("src/c.rs").is_empty());

        // A state file written before pinned notes existed still loads.
        let old = r#"{"schema_version":1,"owner":"acme","repo":"app","number":7,
                      "last_seen_head_oid":null,"updated_at_ms":5}"#;
        let parsed: PrReviewState = serde_json::from_str(old).unwrap();
        assert!(parsed.pinned_notes.is_empty());
    }

    #[test]
    fn remove_pending_comments_removes_only_matching_ids() {
        use crate::pr::review::DiffSide;

        let mut state = PrReviewState::new("acme", "app", 7);
        let comment = |id: &str, line: u64, body: &str| PendingReviewComment {
            id: id.to_owned(),
            path: "src/lib.rs".to_owned(),
            side: DiffSide::Right,
            line,
            body: body.to_owned(),
        };
        state.add_pending_comment(comment("c1", 10, "First"), 100);
        state.add_pending_comment(comment("c2", 20, "Second"), 110);
        state.add_pending_comment(comment("c3", 30, "Queued during submit"), 120);

        // Empty id set is a no-op and does not advance updated_at_ms.
        assert_eq!(state.remove_pending_comments(&HashSet::new(), 150), 0);
        assert_eq!(state.updated_at_ms, 120);
        assert_eq!(state.pending_comments.len(), 3);

        // Unmatched ids are also a no-op.
        let missing = HashSet::from(["unknown".to_owned()]);
        assert_eq!(state.remove_pending_comments(&missing, 160), 0);
        assert_eq!(state.updated_at_ms, 120);

        // Removing the submitted ids leaves comments added afterwards intact.
        let sent = HashSet::from(["c1".to_owned(), "c2".to_owned()]);
        assert_eq!(state.remove_pending_comments(&sent, 200), 2);
        assert_eq!(state.updated_at_ms, 200);
        assert_eq!(state.pending_comments.len(), 1);
        assert_eq!(state.pending_comments[0].id, "c3");
        assert_eq!(state.pending_comments[0].body, "Queued during submit");
    }

    #[test]
    fn comprehension_telemetry_is_summarized_and_redacted() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("telemetry.jsonl");
        let pr = "SecretCorp/internal-repo#99".to_owned();
        let events = [
            ReviewTelemetryEvent::GuideBuilt {
                pr: pr.clone(),
                head_oid: "deadbeef".into(),
                agent: "claude".into(),
                chapters: 4,
                grounded: 9,
                ungrounded: 1,
                ts_ms: 1,
            },
            ReviewTelemetryEvent::InlineAsk {
                pr: pr.clone(),
                path: "src/secret_module.rs".into(),
                ts_ms: 2,
            },
            ReviewTelemetryEvent::BlockRated {
                pr: pr.clone(),
                block_kind: "chapter".into(),
                helpful: true,
                ts_ms: 3,
            },
            ReviewTelemetryEvent::BlockRated {
                pr: pr.clone(),
                block_kind: "orientation".into(),
                helpful: false,
                ts_ms: 4,
            },
            ReviewTelemetryEvent::PostPassRevealed {
                pr: pr.clone(),
                section: "quiz".into(),
                ts_ms: 5,
            },
            ReviewTelemetryEvent::QuizCompleted { pr: pr.clone(), correct: 3, total: 4, ts_ms: 6 },
        ];
        for event in &events {
            append_telemetry_to(&log, event).unwrap();
        }
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains("\"kind\":\"guide_built\""));
        assert!(text.contains("\"kind\":\"quiz_completed\""));

        let redacted = summarize_telemetry_markdown(&log, true);
        assert!(
            redacted.contains("Guides: 1 built (9 grounded / 1 ungrounded claims, 90% grounded)")
        );
        assert!(redacted.contains("Inline asks: 1"));
        assert!(redacted.contains("Block ratings: 1 helpful · 1 not helpful"));
        assert!(redacted.contains("- chapter: 1 helpful · 0 not helpful"));
        assert!(redacted.contains("Post-pass reveals: 1"));
        assert!(redacted.contains("Quizzes: 1 completed, 3/4 correct (75%)"));
        assert!(redacted.contains("PRs inspected: 0 (1 distinct)"));
        for secret in ["SecretCorp", "internal-repo", "secret_module", "deadbeef"] {
            assert!(!redacted.contains(secret), "{secret} leaked");
        }
    }
}
