//! Local-only, opt-in statistics for PR Review and Change Review.
//!
//! When enabled (`reviewTelemetry.enabled = true` in `config.json`), both PR
//! Review and Change Review append structured JSONL events to
//! `review-telemetry.jsonl` (mode `0600` on Unix, rotated at 10 MiB to `.1`).
//! No source code, diff lines, PR titles/bodies, comment text, finding prose,
//! or user prompts are ever recorded automatically.
//!
//! Users can summarize or export redacted bundles (JSON + Markdown debrief)
//! manually to share or feed into a Tempest session so an agent can analyze
//! bottlenecks, verification quality, precision, and usage patterns and
//! improve PR Review and Change Review.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::{Paths, write_atomic, write_atomic_private_under};
use crate::time;

/// Schema version for exported review statistics bundles.
pub const EXPORT_SCHEMA_VERSION: u32 = 1;
/// Maximum size of `review-telemetry.jsonl` before rotating to `.1`.
pub const MAX_TELEMETRY_BYTES: u64 = 10 * 1024 * 1024;
/// Subdirectory under Tempest's data directory for exported statistics bundles.
pub const EXPORTS_DIR: &str = "review-stats-exports";

/// Where a Change Review was started from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewSource {
    Cli,
    Mcp,
    App,
    #[default]
    Other,
}

impl ReviewSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Mcp => "mcp",
            Self::App => "app",
            Self::Other => "other",
        }
    }
}

/// Per-reviewer summary inside a [`ChangeReviewCompletedEvent`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeReviewerStat {
    pub agent: String,
    pub reported: usize,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub succeeded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
}

/// Focused-pass summary inside a [`ChangeReviewCompletedEvent`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusedPassStat {
    pub agent: String,
    pub reported: usize,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub succeeded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
    #[serde(default)]
    pub reaching_fix: usize,
    #[serde(default)]
    pub reaching_ask: usize,
    #[serde(default)]
    pub withheld: usize,
}

/// Structured telemetry payload for a completed Change Review run (PR #54).
/// Contains only counts, timings, enums, and identifiers — never code, diffs,
/// prompts, or finding text.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeReviewCompletedEvent {
    pub review_id: String,
    pub worktree: String,
    pub base: String,
    pub head: String,
    #[serde(default)]
    pub source: ReviewSource,
    #[serde(default)]
    pub has_request: bool,
    #[serde(default)]
    pub request_truncated: bool,
    #[serde(default)]
    pub files_changed: usize,
    #[serde(default)]
    pub additions: usize,
    #[serde(default)]
    pub deletions: usize,
    #[serde(default)]
    pub untracked_files: usize,
    #[serde(default)]
    pub total_duration_ms: u64,
    #[serde(default)]
    pub reviewers_duration_ms: u64,
    #[serde(default)]
    pub pairing_duration_ms: u64,
    #[serde(default)]
    pub check_duration_ms: u64,
    #[serde(default)]
    pub reading_duration_ms: u64,
    #[serde(default)]
    pub harm_duration_ms: u64,
    #[serde(default)]
    pub reviewers: Vec<ChangeReviewerStat>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focused: Option<FocusedPassStat>,
    /// `"skipped"`, `"model"`, `"text_fallback_cap"`, or `"text_fallback_error"`.
    #[serde(default)]
    pub pairing_mode: String,
    #[serde(default)]
    pub pairs_found: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checker_agent: Option<String>,
    #[serde(default)]
    pub fix_count: usize,
    #[serde(default)]
    pub ask_count: usize,
    #[serde(default)]
    pub withheld_count: usize,
    #[serde(default)]
    pub fix_corroborated: usize,
    #[serde(default)]
    pub ask_corroborated: usize,
    #[serde(default)]
    pub fix_unchecked: usize,
    #[serde(default)]
    pub checked_count: usize,
    #[serde(default)]
    pub check_batches: usize,
    #[serde(default)]
    pub check_batch_failures: usize,
    #[serde(default)]
    pub reading_checked_count: usize,
    #[serde(default)]
    pub reading_open_count: usize,
    #[serde(default)]
    pub reading_batch_failures: usize,
    #[serde(default)]
    pub harm_serious_count: usize,
    #[serde(default)]
    pub harm_limited_count: usize,
    #[serde(default)]
    pub harm_unrated_count: usize,
    #[serde(default)]
    pub quote_total: usize,
    #[serde(default)]
    pub quote_found_count: usize,
    #[serde(default)]
    pub passage_total: usize,
    #[serde(default)]
    pub passage_found_count: usize,
    #[serde(default)]
    pub ask_stated_intent: usize,
    #[serde(default)]
    pub ask_open_reading: usize,
    #[serde(default)]
    pub ask_new_path: usize,
    #[serde(default)]
    pub withheld_by_reason: BTreeMap<String, usize>,
    #[serde(default)]
    pub severity_shown: BTreeMap<String, usize>,
    #[serde(default)]
    pub consequence_shown: BTreeMap<String, usize>,
    #[serde(default)]
    pub security_shown: usize,
    #[serde(default)]
    pub grounded_shown: usize,
    #[serde(default)]
    pub ungrounded_shown: usize,
    pub ts_ms: u64,
}

/// Local-only opt-in telemetry events appended to `review-telemetry.jsonl`.
///
/// Covers both PR Review and Change Review (PR #54). All newly added fields on
/// existing variants carry `#[serde(default)]` so logs written by older builds
/// remain readable.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReviewTelemetryEvent {
    // --- PR Review ---
    PrOpened {
        pr: String,
        head_oid: String,
        file_count: usize,
        logic_lines: usize,
        total_lines: usize,
        #[serde(default)]
        mechanical_files: usize,
        #[serde(default)]
        pure_move_files: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diff_load_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cached_guide_hit: Option<bool>,
        ts_ms: u64,
    },
    FileDwell {
        pr: String,
        path: String,
        duration_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_category: Option<String>,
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        #[serde(default)]
        incremental: bool,
        #[serde(default)]
        unplaced_hunks: usize,
        #[serde(default)]
        rejected_quotes: usize,
        #[serde(default)]
        unexplained_files: usize,
        #[serde(default)]
        has_diagram: bool,
        #[serde(default)]
        critique_count: usize,
        #[serde(default)]
        quiz_count: usize,
        ts_ms: u64,
    },
    /// A guide build attempt failed.
    GuideFailed {
        pr: String,
        agent: String,
        duration_ms: u64,
        error_kind: String,
        ts_ms: u64,
    },
    /// The reviewer asked about a selection in place.
    InlineAsk {
        pr: String,
        path: String,
        ts_ms: u64,
    },
    /// An in-place question finished (answered or failed).
    InlineAskFinished {
        pr: String,
        path: String,
        agent: String,
        duration_ms: u64,
        succeeded: bool,
        citations: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_kind: Option<String>,
        ts_ms: u64,
    },
    /// Follow-through action taken on an inline Ask answer (`"pinned"`, `"drafted_comment"`).
    AskAction {
        pr: String,
        action: String,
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
    /// A post-pass critique finding was turned into a draft review comment or summary entry.
    CritiqueAddedToReview {
        pr: String,
        severity: String,
        grounded: bool,
        destination: String,
        ts_ms: u64,
    },
    QuizCompleted {
        pr: String,
        correct: usize,
        total: usize,
        ts_ms: u64,
    },
    /// The reviewer switched between Guided and All Files sidebar modes.
    SidebarModeChanged {
        pr: String,
        mode: String,
        had_guide: bool,
        ts_ms: u64,
    },
    /// The reviewer toggled a PR Review diff/view option (layout, scope, fold_moves, etc.).
    DiffOptionToggled {
        pr: String,
        option: String,
        value: String,
        ts_ms: u64,
    },
    /// An inline line comment or thread reply was posted (no comment text recorded).
    CommentPosted {
        pr: String,
        comment_kind: String,
        succeeded: bool,
        ts_ms: u64,
    },
    /// A PR review was submitted (`approve`, `request_changes`, `comment`).
    ReviewSubmitted {
        pr: String,
        event: String,
        pending_comments: usize,
        has_body: bool,
        duration_ms: u64,
        succeeded: bool,
        ts_ms: u64,
    },
    /// A review thread was resolved or unresolved.
    ThreadResolvedToggled {
        pr: String,
        resolved: bool,
        ts_ms: u64,
    },
    /// The PR Checks panel was opened.
    ChecksPanelOpened {
        pr: String,
        total: usize,
        failing: usize,
        pending: usize,
        passing: usize,
        ts_ms: u64,
    },
    /// Failing check logs were sent to an agent from PR Review.
    CheckFixSent {
        pr: String,
        check_count: usize,
        mode: String,
        target_kind: String,
        ts_ms: u64,
    },
    /// Failed GitHub Actions runs were re-run from PR Review.
    ChecksRerunRequested {
        pr: String,
        run_count: usize,
        ts_ms: u64,
    },

    // --- Change Review (PR #54) ---
    /// A Change Review run completed and produced a report.
    ChangeReviewCompleted(Box<ChangeReviewCompletedEvent>),
    /// A Change Review run failed before producing a report.
    ChangeReviewFailed {
        worktree: String,
        #[serde(default)]
        source: ReviewSource,
        duration_ms: u64,
        error_kind: String,
        ts_ms: u64,
    },
    /// A saved Change Review report page was opened in the app.
    ChangeReviewPageOpened {
        worktree: String,
        review_id: String,
        source: String,
        ts_ms: u64,
    },
}

/// Classify a failure message into a coarse, safe category without leaking
/// paths, code, or raw stderr.
pub fn classify_error(message: &str) -> String {
    let lower = message.to_ascii_lowercase();
    if lower.contains("timed out") || lower.contains("timeout") {
        "timeout".to_owned()
    } else if lower.contains("not valid json")
        || lower.contains("no json")
        || lower.contains("parse")
    {
        "invalid_json".to_owned()
    } else if lower.contains("schema")
        || lower.contains("no list of")
        || lower.contains("could be read")
    {
        "schema_mismatch".to_owned()
    } else if lower.contains("nothing to review") || lower.contains("no changes") {
        "no_changes".to_owned()
    } else if lower.contains("no agent")
        || lower.contains("not installed")
        || lower.contains("not found on path")
    {
        "no_agent".to_owned()
    } else if lower.contains("rate limit") || lower.contains("429") || lower.contains("quota") {
        "rate_limit".to_owned()
    } else if lower.contains("git") {
        "git_error".to_owned()
    } else if lower.contains("gh ") || lower.contains("github") {
        "gh_error".to_owned()
    } else if lower.contains("network")
        || lower.contains("connection")
        || lower.contains("dns")
        || lower.contains("resolve host")
    {
        "network".to_owned()
    } else if lower.contains("cancel") {
        "cancelled".to_owned()
    } else if lower.contains("panic") {
        "panic".to_owned()
    } else {
        "other".to_owned()
    }
}

/// Path of the rotated backup telemetry log (`review-telemetry.jsonl.1`).
pub fn rotated_path(path: &Path) -> PathBuf {
    let mut rotated = path.as_os_str().to_owned();
    rotated.push(".1");
    PathBuf::from(rotated)
}

/// Append one telemetry event as a single JSON line to `path` with private
/// `0600` permissions on Unix and 10 MiB single-file rotation.
pub fn append_telemetry_to(path: &Path, event: &ReviewTelemetryEvent) -> Result<(), String> {
    append_telemetry_to_with_limit(path, event, MAX_TELEMETRY_BYTES)
}

fn append_telemetry_to_with_limit(
    path: &Path,
    event: &ReviewTelemetryEvent,
    max_bytes: u64,
) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut line = serde_json::to_string(event).map_err(|e| e.to_string())?;
    line.push('\n');
    if let Ok(meta) = fs::metadata(path)
        && meta.len().saturating_add(line.len() as u64) >= max_bytes
    {
        let _ = fs::rename(path, rotated_path(path));
    }
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
    }
    file.write_all(line.as_bytes()).map_err(|e| e.to_string())
}

pub fn append_telemetry(paths: &Paths, event: &ReviewTelemetryEvent) -> Result<(), String> {
    append_telemetry_to(&paths.review_telemetry_file(), event)
}

/// Read all valid telemetry events from the rotated `.1` file (if present) and
/// `path`, preserving chronological append order.
pub fn read_events(path: &Path) -> Vec<ReviewTelemetryEvent> {
    let mut events = Vec::new();
    for candidate in [rotated_path(path), path.to_path_buf()] {
        let Ok(text) = fs::read_to_string(&candidate) else {
            continue;
        };
        for line in text.lines() {
            if let Ok(event) = serde_json::from_str::<ReviewTelemetryEvent>(line) {
                events.push(event);
            }
        }
    }
    events
}

/// Current local statistics status (for Settings and `tempest review stats status`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelemetryStatus {
    pub enabled: bool,
    pub log_path: String,
    pub event_count: usize,
    pub pr_review_events: usize,
    pub change_review_events: usize,
    pub size_bytes: u64,
}

pub fn status(paths: &Paths, enabled: bool) -> TelemetryStatus {
    let path = paths.review_telemetry_file();
    let events = read_events(&path);
    let mut pr_review_events = 0usize;
    let mut change_review_events = 0usize;
    for event in &events {
        if is_change_review_event(event) {
            change_review_events += 1;
        } else {
            pr_review_events += 1;
        }
    }
    let size_bytes = [rotated_path(&path), path.clone()]
        .into_iter()
        .filter_map(|p| fs::metadata(p).ok().map(|m| m.len()))
        .sum();
    TelemetryStatus {
        enabled,
        log_path: path.to_string_lossy().into_owned(),
        event_count: events.len(),
        pr_review_events,
        change_review_events,
        size_bytes,
    }
}

/// Delete the local telemetry log and its rotated backup.
pub fn clear_telemetry(paths: &Paths) -> Result<bool, String> {
    let path = paths.review_telemetry_file();
    let mut removed_any = false;
    for candidate in [path.clone(), rotated_path(&path)] {
        if candidate.exists() {
            fs::remove_file(&candidate)
                .map_err(|e| format!("Could not remove {}: {e}", candidate.display()))?;
            removed_any = true;
        }
    }
    Ok(removed_any)
}

fn is_change_review_event(event: &ReviewTelemetryEvent) -> bool {
    matches!(
        event,
        ReviewTelemetryEvent::ChangeReviewCompleted(_)
            | ReviewTelemetryEvent::ChangeReviewFailed { .. }
            | ReviewTelemetryEvent::ChangeReviewPageOpened { .. }
    )
}

// --- Redaction ---

#[derive(Default)]
struct Redactor {
    redact: bool,
    prs: BTreeMap<String, usize>,
    worktrees: BTreeMap<String, usize>,
    files: BTreeMap<String, usize>,
    shas: BTreeMap<String, usize>,
    reviews: BTreeMap<String, usize>,
    local_models: BTreeMap<String, usize>,
}

impl Redactor {
    fn new(redact: bool) -> Self {
        Self { redact, ..Default::default() }
    }

    fn pr(&mut self, value: &str) -> String {
        if !self.redact || value == "general" || value.is_empty() {
            return value.to_owned();
        }
        let next = self.prs.len() + 1;
        let id = *self.prs.entry(value.to_owned()).or_insert(next);
        format!("PR-{id}")
    }

    fn worktree(&mut self, value: &str) -> String {
        if !self.redact || value.is_empty() {
            return value.to_owned();
        }
        let next = self.worktrees.len() + 1;
        let id = *self.worktrees.entry(value.to_owned()).or_insert(next);
        format!("WT-{id}")
    }

    fn file(&mut self, value: &str) -> String {
        if !self.redact || value.is_empty() {
            return value.to_owned();
        }
        let next = self.files.len() + 1;
        let id = *self.files.entry(value.to_owned()).or_insert(next);
        match safe_extension(value) {
            Some(ext) => format!("file-{id}.{ext}"),
            None => format!("file-{id}"),
        }
    }

    fn sha(&mut self, value: &str) -> String {
        if !self.redact || value.is_empty() {
            return value.to_owned();
        }
        let next = self.shas.len() + 1;
        let id = *self.shas.entry(value.to_owned()).or_insert(next);
        format!("sha-{id}")
    }

    fn review_id(&mut self, value: &str) -> String {
        if !self.redact || value.is_empty() {
            return value.to_owned();
        }
        let next = self.reviews.len() + 1;
        let id = *self.reviews.entry(value.to_owned()).or_insert(next);
        format!("cr-{id}")
    }

    /// Pseudonymize custom local oMLX model IDs (which may be filesystem paths
    /// such as `/Users/alice/private-project/models/Q`) in redacted telemetry
    /// exports while keeping built-in agent names, mixed paid suffixes, and the
    /// default model ID.
    fn checker_agent(&mut self, value: &str) -> String {
        if !self.redact || value.is_empty() {
            return value.to_owned();
        }
        if let Some(rest) = value.strip_prefix("oMLX (")
            && let Some((model, tail)) = rest.rsplit_once(')')
        {
            if model == crate::config::DEFAULT_CHANGE_REVIEW_OMLX_MODEL {
                return value.to_owned();
            }
            let next = self.local_models.len() + 1;
            let id = *self.local_models.entry(model.to_owned()).or_insert(next);
            return format!("oMLX (model-{id}){tail}");
        }
        value.to_owned()
    }

    fn apply(&mut self, event: &ReviewTelemetryEvent) -> ReviewTelemetryEvent {
        match event {
            ReviewTelemetryEvent::PrOpened {
                pr,
                head_oid,
                file_count,
                logic_lines,
                total_lines,
                mechanical_files,
                pure_move_files,
                diff_load_ms,
                cached_guide_hit,
                ts_ms,
            } => ReviewTelemetryEvent::PrOpened {
                pr: self.pr(pr),
                head_oid: self.sha(head_oid),
                file_count: *file_count,
                logic_lines: *logic_lines,
                total_lines: *total_lines,
                mechanical_files: *mechanical_files,
                pure_move_files: *pure_move_files,
                diff_load_ms: *diff_load_ms,
                cached_guide_hit: *cached_guide_hit,
                ts_ms: *ts_ms,
            },
            ReviewTelemetryEvent::FileDwell { pr, path, duration_ms, file_category, ts_ms } => {
                ReviewTelemetryEvent::FileDwell {
                    pr: self.pr(pr),
                    path: self.file(path),
                    duration_ms: *duration_ms,
                    file_category: file_category.clone(),
                    ts_ms: *ts_ms,
                }
            }
            ReviewTelemetryEvent::FileViewedToggled { pr, path, viewed, ts_ms } => {
                ReviewTelemetryEvent::FileViewedToggled {
                    pr: self.pr(pr),
                    path: self.file(path),
                    viewed: *viewed,
                    ts_ms: *ts_ms,
                }
            }
            ReviewTelemetryEvent::InterdiffAcknowledged { pr, changed_files, ts_ms } => {
                ReviewTelemetryEvent::InterdiffAcknowledged {
                    pr: self.pr(pr),
                    changed_files: *changed_files,
                    ts_ms: *ts_ms,
                }
            }
            ReviewTelemetryEvent::EditorOpened { pr, path, line, ts_ms } => {
                ReviewTelemetryEvent::EditorOpened {
                    pr: self.pr(pr),
                    path: self.file(path),
                    line: *line,
                    ts_ms: *ts_ms,
                }
            }
            ReviewTelemetryEvent::FeedbackNote { pr, note, ts_ms } => {
                ReviewTelemetryEvent::FeedbackNote {
                    pr: self.pr(pr),
                    note: note.clone(),
                    ts_ms: *ts_ms,
                }
            }
            ReviewTelemetryEvent::GuideBuilt {
                pr,
                head_oid,
                agent,
                chapters,
                grounded,
                ungrounded,
                duration_ms,
                incremental,
                unplaced_hunks,
                rejected_quotes,
                unexplained_files,
                has_diagram,
                critique_count,
                quiz_count,
                ts_ms,
            } => ReviewTelemetryEvent::GuideBuilt {
                pr: self.pr(pr),
                head_oid: self.sha(head_oid),
                agent: agent.clone(),
                chapters: *chapters,
                grounded: *grounded,
                ungrounded: *ungrounded,
                duration_ms: *duration_ms,
                incremental: *incremental,
                unplaced_hunks: *unplaced_hunks,
                rejected_quotes: *rejected_quotes,
                unexplained_files: *unexplained_files,
                has_diagram: *has_diagram,
                critique_count: *critique_count,
                quiz_count: *quiz_count,
                ts_ms: *ts_ms,
            },
            ReviewTelemetryEvent::GuideFailed { pr, agent, duration_ms, error_kind, ts_ms } => {
                ReviewTelemetryEvent::GuideFailed {
                    pr: self.pr(pr),
                    agent: agent.clone(),
                    duration_ms: *duration_ms,
                    error_kind: error_kind.clone(),
                    ts_ms: *ts_ms,
                }
            }
            ReviewTelemetryEvent::InlineAsk { pr, path, ts_ms } => {
                ReviewTelemetryEvent::InlineAsk {
                    pr: self.pr(pr),
                    path: self.file(path),
                    ts_ms: *ts_ms,
                }
            }
            ReviewTelemetryEvent::InlineAskFinished {
                pr,
                path,
                agent,
                duration_ms,
                succeeded,
                citations,
                error_kind,
                ts_ms,
            } => ReviewTelemetryEvent::InlineAskFinished {
                pr: self.pr(pr),
                path: self.file(path),
                agent: agent.clone(),
                duration_ms: *duration_ms,
                succeeded: *succeeded,
                citations: *citations,
                error_kind: error_kind.clone(),
                ts_ms: *ts_ms,
            },
            ReviewTelemetryEvent::AskAction { pr, action, ts_ms } => {
                ReviewTelemetryEvent::AskAction {
                    pr: self.pr(pr),
                    action: action.clone(),
                    ts_ms: *ts_ms,
                }
            }
            ReviewTelemetryEvent::BlockRated { pr, block_kind, helpful, ts_ms } => {
                ReviewTelemetryEvent::BlockRated {
                    pr: self.pr(pr),
                    block_kind: block_kind.clone(),
                    helpful: *helpful,
                    ts_ms: *ts_ms,
                }
            }
            ReviewTelemetryEvent::PostPassRevealed { pr, section, ts_ms } => {
                ReviewTelemetryEvent::PostPassRevealed {
                    pr: self.pr(pr),
                    section: section.clone(),
                    ts_ms: *ts_ms,
                }
            }
            ReviewTelemetryEvent::CritiqueAddedToReview {
                pr,
                severity,
                grounded,
                destination,
                ts_ms,
            } => ReviewTelemetryEvent::CritiqueAddedToReview {
                pr: self.pr(pr),
                severity: severity.clone(),
                grounded: *grounded,
                destination: destination.clone(),
                ts_ms: *ts_ms,
            },
            ReviewTelemetryEvent::QuizCompleted { pr, correct, total, ts_ms } => {
                ReviewTelemetryEvent::QuizCompleted {
                    pr: self.pr(pr),
                    correct: *correct,
                    total: *total,
                    ts_ms: *ts_ms,
                }
            }
            ReviewTelemetryEvent::SidebarModeChanged { pr, mode, had_guide, ts_ms } => {
                ReviewTelemetryEvent::SidebarModeChanged {
                    pr: self.pr(pr),
                    mode: mode.clone(),
                    had_guide: *had_guide,
                    ts_ms: *ts_ms,
                }
            }
            ReviewTelemetryEvent::DiffOptionToggled { pr, option, value, ts_ms } => {
                ReviewTelemetryEvent::DiffOptionToggled {
                    pr: self.pr(pr),
                    option: option.clone(),
                    value: value.clone(),
                    ts_ms: *ts_ms,
                }
            }
            ReviewTelemetryEvent::CommentPosted { pr, comment_kind, succeeded, ts_ms } => {
                ReviewTelemetryEvent::CommentPosted {
                    pr: self.pr(pr),
                    comment_kind: comment_kind.clone(),
                    succeeded: *succeeded,
                    ts_ms: *ts_ms,
                }
            }
            ReviewTelemetryEvent::ReviewSubmitted {
                pr,
                event,
                pending_comments,
                has_body,
                duration_ms,
                succeeded,
                ts_ms,
            } => ReviewTelemetryEvent::ReviewSubmitted {
                pr: self.pr(pr),
                event: event.clone(),
                pending_comments: *pending_comments,
                has_body: *has_body,
                duration_ms: *duration_ms,
                succeeded: *succeeded,
                ts_ms: *ts_ms,
            },
            ReviewTelemetryEvent::ThreadResolvedToggled { pr, resolved, ts_ms } => {
                ReviewTelemetryEvent::ThreadResolvedToggled {
                    pr: self.pr(pr),
                    resolved: *resolved,
                    ts_ms: *ts_ms,
                }
            }
            ReviewTelemetryEvent::ChecksPanelOpened {
                pr,
                total,
                failing,
                pending,
                passing,
                ts_ms,
            } => ReviewTelemetryEvent::ChecksPanelOpened {
                pr: self.pr(pr),
                total: *total,
                failing: *failing,
                pending: *pending,
                passing: *passing,
                ts_ms: *ts_ms,
            },
            ReviewTelemetryEvent::CheckFixSent { pr, check_count, mode, target_kind, ts_ms } => {
                ReviewTelemetryEvent::CheckFixSent {
                    pr: self.pr(pr),
                    check_count: *check_count,
                    mode: mode.clone(),
                    target_kind: target_kind.clone(),
                    ts_ms: *ts_ms,
                }
            }
            ReviewTelemetryEvent::ChecksRerunRequested { pr, run_count, ts_ms } => {
                ReviewTelemetryEvent::ChecksRerunRequested {
                    pr: self.pr(pr),
                    run_count: *run_count,
                    ts_ms: *ts_ms,
                }
            }
            ReviewTelemetryEvent::ChangeReviewCompleted(completed) => {
                let mut cloned = (**completed).clone();
                cloned.review_id = self.review_id(&cloned.review_id);
                cloned.worktree = self.worktree(&cloned.worktree);
                cloned.base = self.sha(&cloned.base);
                cloned.head = self.sha(&cloned.head);
                cloned.checker_agent =
                    cloned.checker_agent.as_deref().map(|agent| self.checker_agent(agent));
                ReviewTelemetryEvent::ChangeReviewCompleted(Box::new(cloned))
            }
            ReviewTelemetryEvent::ChangeReviewFailed {
                worktree,
                source,
                duration_ms,
                error_kind,
                ts_ms,
            } => ReviewTelemetryEvent::ChangeReviewFailed {
                worktree: self.worktree(worktree),
                source: *source,
                duration_ms: *duration_ms,
                error_kind: error_kind.clone(),
                ts_ms: *ts_ms,
            },
            ReviewTelemetryEvent::ChangeReviewPageOpened { worktree, review_id, source, ts_ms } => {
                ReviewTelemetryEvent::ChangeReviewPageOpened {
                    worktree: self.worktree(worktree),
                    review_id: self.review_id(review_id),
                    source: source.clone(),
                    ts_ms: *ts_ms,
                }
            }
        }
    }
}

fn safe_extension(path: &str) -> Option<String> {
    let ext = Path::new(path).extension()?.to_str()?;
    if (1..=10).contains(&ext.len()) && ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
        Some(ext.to_ascii_lowercase())
    } else {
        None
    }
}

// --- Aggregation & Export ---

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LatencyStats {
    pub count: usize,
    pub p50_ms: u64,
    pub p95_ms: u64,
    pub max_ms: u64,
}

impl LatencyStats {
    fn from_samples(mut samples: Vec<u64>) -> Option<Self> {
        if samples.is_empty() {
            return None;
        }
        samples.sort_unstable();
        let len = samples.len();
        let p50_ms = samples[(len - 1) / 2];
        let p95_ix = ((len - 1) * 95) / 100;
        let p95_ms = samples[p95_ix];
        let max_ms = samples[len - 1];
        Some(Self { count: len, p50_ms, p95_ms, max_ms })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RatingCounts {
    pub helpful: usize,
    pub not_helpful: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentStats {
    pub runs: usize,
    pub failures: usize,
    pub total_reported: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency: Option<LatencyStats>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub error_kinds: BTreeMap<String, usize>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrReviewSummary {
    pub prs_opened: usize,
    pub distinct_prs: usize,
    pub total_files: usize,
    pub mechanical_files: usize,
    pub pure_move_files: usize,
    pub logic_lines: usize,
    pub total_lines: usize,
    pub cached_guide_hits: usize,
    pub cached_guide_misses: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff_load_latency: Option<LatencyStats>,
    pub dwell_events: usize,
    pub dwell_total_ms: u64,
    pub dwell_by_category_ms: BTreeMap<String, u64>,
    pub viewed_toggles: usize,
    pub interdiffs_acknowledged: usize,
    pub editor_opens: usize,
    pub guides_built: usize,
    pub guides_incremental: usize,
    pub guides_failed: usize,
    pub guide_error_kinds: BTreeMap<String, usize>,
    pub guides_by_agent: BTreeMap<String, usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guide_build_latency: Option<LatencyStats>,
    pub guide_grounded_claims: usize,
    pub guide_ungrounded_claims: usize,
    pub guide_unplaced_hunks: usize,
    pub guide_rejected_quotes: usize,
    pub guide_unexplained_files: usize,
    pub guide_critique_findings: usize,
    pub guide_quiz_questions: usize,
    pub inline_asks: usize,
    pub inline_asks_succeeded: usize,
    pub inline_asks_failed: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inline_ask_latency: Option<LatencyStats>,
    pub ask_pinned: usize,
    pub ask_drafted_comment: usize,
    pub helpful_ratings: usize,
    pub unhelpful_ratings: usize,
    pub ratings_by_block_kind: BTreeMap<String, RatingCounts>,
    pub post_pass_reveals: BTreeMap<String, usize>,
    pub critique_added_to_review: usize,
    pub critique_added_by_severity: BTreeMap<String, usize>,
    pub critique_added_by_destination: BTreeMap<String, usize>,
    pub quizzes_completed: usize,
    pub quiz_correct: usize,
    pub quiz_total: usize,
    pub sidebar_switches_to_all_with_guide: usize,
    pub sidebar_switches_to_guided: usize,
    pub diff_option_toggles: BTreeMap<String, usize>,
    pub comments_posted: usize,
    pub comment_failures: usize,
    pub reviews_submitted: usize,
    pub review_submit_failures: usize,
    pub reviews_by_event: BTreeMap<String, usize>,
    pub threads_resolved_toggled: usize,
    pub checks_panel_opens: usize,
    pub check_fixes_sent: usize,
    pub checks_reruns_requested: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepeatReviewStats {
    pub repeat_pairs: usize,
    pub fix_before_total: usize,
    pub fix_after_total: usize,
    pub clean_after_fix: usize,
    pub total_line_delta: i64,
    pub total_file_delta: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeReviewSummary {
    pub runs_completed: usize,
    pub runs_failed: usize,
    pub distinct_worktrees: usize,
    pub clean_runs: usize,
    pub runs_with_request: usize,
    pub request_truncated_runs: usize,
    pub runs_by_source: BTreeMap<String, usize>,
    pub failure_error_kinds: BTreeMap<String, usize>,
    pub page_opens: BTreeMap<String, usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_latency: Option<LatencyStats>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewers_latency: Option<LatencyStats>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pairing_latency: Option<LatencyStats>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_latency: Option<LatencyStats>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reading_latency: Option<LatencyStats>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub harm_latency: Option<LatencyStats>,
    pub reviewers_by_agent: BTreeMap<String, AgentStats>,
    pub focused_runs: usize,
    pub focused_failures: usize,
    pub focused_reported: usize,
    pub focused_reaching_fix: usize,
    pub focused_reaching_ask: usize,
    pub focused_withheld: usize,
    pub pairing_modes: BTreeMap<String, usize>,
    pub total_pairs_found: usize,
    pub fix_total: usize,
    pub ask_total: usize,
    pub withheld_total: usize,
    pub fix_corroborated: usize,
    pub ask_corroborated: usize,
    pub fix_unchecked: usize,
    pub checked_total: usize,
    pub check_batches: usize,
    pub check_batch_failures: usize,
    pub reading_checked: usize,
    pub reading_open: usize,
    pub reading_batch_failures: usize,
    pub harm_serious: usize,
    pub harm_limited: usize,
    pub harm_unrated: usize,
    pub quote_total: usize,
    pub quote_found: usize,
    pub passage_total: usize,
    pub passage_found: usize,
    pub ask_stated_intent: usize,
    pub ask_open_reading: usize,
    pub ask_new_path: usize,
    pub withheld_by_reason: BTreeMap<String, usize>,
    pub severity_shown: BTreeMap<String, usize>,
    pub consequence_shown: BTreeMap<String, usize>,
    pub security_shown: usize,
    pub grounded_shown: usize,
    pub ungrounded_shown: usize,
    pub repeat_reviews: RepeatReviewStats,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeedbackNoteEntry {
    pub pr: String,
    pub note: String,
    pub ts_ms: u64,
}

/// Self-contained statistics export bundle designed to be shared manually or
/// handed directly to a Tempest session for self-improvement analysis.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewStatsBundle {
    pub schema_version: u32,
    pub tempest_version: String,
    pub exported_at: String,
    pub redacted: bool,
    pub event_count: usize,
    pub pr_review: PrReviewSummary,
    pub change_review: ChangeReviewSummary,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<FeedbackNoteEntry>,
    pub events: Vec<ReviewTelemetryEvent>,
}

/// Files created by [`export_bundle_files`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportedStats {
    pub json_path: PathBuf,
    pub markdown_path: PathBuf,
    pub event_count: usize,
    pub redacted: bool,
}

/// Build an aggregated, optionally redacted [`ReviewStatsBundle`] from raw events.
pub fn build_bundle_from_events(
    raw_events: &[ReviewTelemetryEvent],
    redact_names: bool,
) -> ReviewStatsBundle {
    let mut redactor = Redactor::new(redact_names);
    let events: Vec<ReviewTelemetryEvent> = raw_events.iter().map(|e| redactor.apply(e)).collect();

    let mut pr_summary = PrReviewSummary::default();
    let mut cr_summary = ChangeReviewSummary::default();
    let mut notes = Vec::new();

    let mut distinct_prs: HashSet<String> = HashSet::new();
    let mut diff_load_samples = Vec::new();
    let mut guide_build_samples = Vec::new();
    let mut inline_ask_samples = Vec::new();

    let mut distinct_worktrees: HashSet<String> = HashSet::new();
    let mut cr_total_samples = Vec::new();
    let mut cr_reviewers_samples = Vec::new();
    let mut cr_pairing_samples = Vec::new();
    let mut cr_check_samples = Vec::new();
    let mut cr_reading_samples = Vec::new();
    let mut cr_harm_samples = Vec::new();
    let mut agent_latencies: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    // Track sequential Change Reviews per (worktree, base) to measure fix-loop effectiveness.
    let mut last_review_by_branch: BTreeMap<(String, String), (usize, usize, usize)> =
        BTreeMap::new();

    for event in &events {
        match event {
            ReviewTelemetryEvent::PrOpened {
                pr,
                file_count,
                logic_lines,
                total_lines,
                mechanical_files,
                pure_move_files,
                diff_load_ms,
                cached_guide_hit,
                ..
            } => {
                if pr != "general" && !pr.is_empty() {
                    distinct_prs.insert(pr.clone());
                }
                pr_summary.prs_opened += 1;
                pr_summary.total_files += *file_count;
                pr_summary.mechanical_files += *mechanical_files;
                pr_summary.pure_move_files += *pure_move_files;
                pr_summary.logic_lines += *logic_lines;
                pr_summary.total_lines += *total_lines;
                if let Some(ms) = diff_load_ms {
                    diff_load_samples.push(*ms);
                }
                match cached_guide_hit {
                    Some(true) => pr_summary.cached_guide_hits += 1,
                    Some(false) => pr_summary.cached_guide_misses += 1,
                    None => {}
                }
            }
            ReviewTelemetryEvent::FileDwell { pr, duration_ms, file_category, .. } => {
                if pr != "general" && !pr.is_empty() {
                    distinct_prs.insert(pr.clone());
                }
                pr_summary.dwell_events += 1;
                pr_summary.dwell_total_ms += *duration_ms;
                if let Some(cat) = file_category {
                    *pr_summary.dwell_by_category_ms.entry(cat.clone()).or_default() +=
                        *duration_ms;
                }
            }
            ReviewTelemetryEvent::FileViewedToggled { pr, .. } => {
                if pr != "general" && !pr.is_empty() {
                    distinct_prs.insert(pr.clone());
                }
                pr_summary.viewed_toggles += 1;
            }
            ReviewTelemetryEvent::InterdiffAcknowledged { pr, .. } => {
                if pr != "general" && !pr.is_empty() {
                    distinct_prs.insert(pr.clone());
                }
                pr_summary.interdiffs_acknowledged += 1;
            }
            ReviewTelemetryEvent::EditorOpened { pr, .. } => {
                if pr != "general" && !pr.is_empty() {
                    distinct_prs.insert(pr.clone());
                }
                pr_summary.editor_opens += 1;
            }
            ReviewTelemetryEvent::FeedbackNote { pr, note, ts_ms } => {
                if pr != "general" && !pr.is_empty() {
                    distinct_prs.insert(pr.clone());
                }
                notes.push(FeedbackNoteEntry { pr: pr.clone(), note: note.clone(), ts_ms: *ts_ms });
            }
            ReviewTelemetryEvent::GuideBuilt {
                pr,
                agent,
                grounded,
                ungrounded,
                duration_ms,
                incremental,
                unplaced_hunks,
                rejected_quotes,
                unexplained_files,
                critique_count,
                quiz_count,
                ..
            } => {
                if pr != "general" && !pr.is_empty() {
                    distinct_prs.insert(pr.clone());
                }
                pr_summary.guides_built += 1;
                if *incremental {
                    pr_summary.guides_incremental += 1;
                }
                *pr_summary.guides_by_agent.entry(agent.clone()).or_default() += 1;
                if let Some(ms) = duration_ms {
                    guide_build_samples.push(*ms);
                }
                pr_summary.guide_grounded_claims += *grounded;
                pr_summary.guide_ungrounded_claims += *ungrounded;
                pr_summary.guide_unplaced_hunks += *unplaced_hunks;
                pr_summary.guide_rejected_quotes += *rejected_quotes;
                pr_summary.guide_unexplained_files += *unexplained_files;
                pr_summary.guide_critique_findings += *critique_count;
                pr_summary.guide_quiz_questions += *quiz_count;
            }
            ReviewTelemetryEvent::GuideFailed { pr, duration_ms, error_kind, .. } => {
                if pr != "general" && !pr.is_empty() {
                    distinct_prs.insert(pr.clone());
                }
                pr_summary.guides_failed += 1;
                guide_build_samples.push(*duration_ms);
                *pr_summary.guide_error_kinds.entry(error_kind.clone()).or_default() += 1;
            }
            ReviewTelemetryEvent::InlineAsk { pr, .. } => {
                if pr != "general" && !pr.is_empty() {
                    distinct_prs.insert(pr.clone());
                }
                pr_summary.inline_asks += 1;
            }
            ReviewTelemetryEvent::InlineAskFinished { pr, duration_ms, succeeded, .. } => {
                if pr != "general" && !pr.is_empty() {
                    distinct_prs.insert(pr.clone());
                }
                if *succeeded {
                    pr_summary.inline_asks_succeeded += 1;
                } else {
                    pr_summary.inline_asks_failed += 1;
                }
                inline_ask_samples.push(*duration_ms);
            }
            ReviewTelemetryEvent::AskAction { pr, action, .. } => {
                if pr != "general" && !pr.is_empty() {
                    distinct_prs.insert(pr.clone());
                }
                match action.as_str() {
                    "pinned" => pr_summary.ask_pinned += 1,
                    "drafted_comment" => pr_summary.ask_drafted_comment += 1,
                    _ => {}
                }
            }
            ReviewTelemetryEvent::BlockRated { pr, block_kind, helpful, .. } => {
                if pr != "general" && !pr.is_empty() {
                    distinct_prs.insert(pr.clone());
                }
                let entry = pr_summary.ratings_by_block_kind.entry(block_kind.clone()).or_default();
                if *helpful {
                    pr_summary.helpful_ratings += 1;
                    entry.helpful += 1;
                } else {
                    pr_summary.unhelpful_ratings += 1;
                    entry.not_helpful += 1;
                }
            }
            ReviewTelemetryEvent::PostPassRevealed { pr, section, .. } => {
                if pr != "general" && !pr.is_empty() {
                    distinct_prs.insert(pr.clone());
                }
                *pr_summary.post_pass_reveals.entry(section.clone()).or_default() += 1;
            }
            ReviewTelemetryEvent::CritiqueAddedToReview { pr, severity, destination, .. } => {
                if pr != "general" && !pr.is_empty() {
                    distinct_prs.insert(pr.clone());
                }
                pr_summary.critique_added_to_review += 1;
                *pr_summary.critique_added_by_severity.entry(severity.clone()).or_default() += 1;
                *pr_summary
                    .critique_added_by_destination
                    .entry(destination.clone())
                    .or_default() += 1;
            }
            ReviewTelemetryEvent::QuizCompleted { pr, correct, total, .. } => {
                if pr != "general" && !pr.is_empty() {
                    distinct_prs.insert(pr.clone());
                }
                pr_summary.quizzes_completed += 1;
                pr_summary.quiz_correct += *correct;
                pr_summary.quiz_total += *total;
            }
            ReviewTelemetryEvent::SidebarModeChanged { pr, mode, had_guide, .. } => {
                if pr != "general" && !pr.is_empty() {
                    distinct_prs.insert(pr.clone());
                }
                if mode == "all_files" && *had_guide {
                    pr_summary.sidebar_switches_to_all_with_guide += 1;
                } else if mode == "guided" {
                    pr_summary.sidebar_switches_to_guided += 1;
                }
            }
            ReviewTelemetryEvent::DiffOptionToggled { pr, option, value, .. } => {
                if pr != "general" && !pr.is_empty() {
                    distinct_prs.insert(pr.clone());
                }
                let key = format!("{option}={value}");
                *pr_summary.diff_option_toggles.entry(key).or_default() += 1;
            }
            ReviewTelemetryEvent::CommentPosted { pr, succeeded, .. } => {
                if pr != "general" && !pr.is_empty() {
                    distinct_prs.insert(pr.clone());
                }
                if *succeeded {
                    pr_summary.comments_posted += 1;
                } else {
                    pr_summary.comment_failures += 1;
                }
            }
            ReviewTelemetryEvent::ReviewSubmitted { pr, event, succeeded, .. } => {
                if pr != "general" && !pr.is_empty() {
                    distinct_prs.insert(pr.clone());
                }
                if *succeeded {
                    pr_summary.reviews_submitted += 1;
                    *pr_summary.reviews_by_event.entry(event.clone()).or_default() += 1;
                } else {
                    pr_summary.review_submit_failures += 1;
                }
            }
            ReviewTelemetryEvent::ThreadResolvedToggled { pr, .. } => {
                if pr != "general" && !pr.is_empty() {
                    distinct_prs.insert(pr.clone());
                }
                pr_summary.threads_resolved_toggled += 1;
            }
            ReviewTelemetryEvent::ChecksPanelOpened { pr, .. } => {
                if pr != "general" && !pr.is_empty() {
                    distinct_prs.insert(pr.clone());
                }
                pr_summary.checks_panel_opens += 1;
            }
            ReviewTelemetryEvent::CheckFixSent { pr, .. } => {
                if pr != "general" && !pr.is_empty() {
                    distinct_prs.insert(pr.clone());
                }
                pr_summary.check_fixes_sent += 1;
            }
            ReviewTelemetryEvent::ChecksRerunRequested { pr, .. } => {
                if pr != "general" && !pr.is_empty() {
                    distinct_prs.insert(pr.clone());
                }
                pr_summary.checks_reruns_requested += 1;
            }
            ReviewTelemetryEvent::ChangeReviewCompleted(c) => {
                if !c.worktree.is_empty() {
                    distinct_worktrees.insert(c.worktree.clone());
                }
                cr_summary.runs_completed += 1;
                if c.fix_count == 0 && c.ask_count == 0 {
                    cr_summary.clean_runs += 1;
                }
                if c.has_request {
                    cr_summary.runs_with_request += 1;
                }
                if c.request_truncated {
                    cr_summary.request_truncated_runs += 1;
                }
                *cr_summary.runs_by_source.entry(c.source.as_str().to_owned()).or_default() += 1;
                cr_total_samples.push(c.total_duration_ms);
                cr_reviewers_samples.push(c.reviewers_duration_ms);
                if c.pairing_duration_ms > 0 {
                    cr_pairing_samples.push(c.pairing_duration_ms);
                }
                if c.check_duration_ms > 0 {
                    cr_check_samples.push(c.check_duration_ms);
                }
                if c.reading_duration_ms > 0 {
                    cr_reading_samples.push(c.reading_duration_ms);
                }
                if c.harm_duration_ms > 0 {
                    cr_harm_samples.push(c.harm_duration_ms);
                }
                for rev in &c.reviewers {
                    // Collapse "Claude 1" / "Claude 2" into "Claude" for per-agent rollup.
                    let base_agent = normalize_agent_name(&rev.agent);
                    let stat = cr_summary.reviewers_by_agent.entry(base_agent.clone()).or_default();
                    stat.runs += 1;
                    stat.total_reported += rev.reported;
                    if !rev.succeeded {
                        stat.failures += 1;
                        if let Some(kind) = &rev.error_kind {
                            *stat.error_kinds.entry(kind.clone()).or_default() += 1;
                        }
                    }
                    if rev.duration_ms > 0 {
                        agent_latencies.entry(base_agent).or_default().push(rev.duration_ms);
                    }
                }
                if let Some(focused) = &c.focused {
                    cr_summary.focused_runs += 1;
                    if !focused.succeeded {
                        cr_summary.focused_failures += 1;
                    }
                    cr_summary.focused_reported += focused.reported;
                    cr_summary.focused_reaching_fix += focused.reaching_fix;
                    cr_summary.focused_reaching_ask += focused.reaching_ask;
                    cr_summary.focused_withheld += focused.withheld;
                }
                if !c.pairing_mode.is_empty() {
                    *cr_summary.pairing_modes.entry(c.pairing_mode.clone()).or_default() += 1;
                }
                cr_summary.total_pairs_found += c.pairs_found;
                cr_summary.fix_total += c.fix_count;
                cr_summary.ask_total += c.ask_count;
                cr_summary.withheld_total += c.withheld_count;
                cr_summary.fix_corroborated += c.fix_corroborated;
                cr_summary.ask_corroborated += c.ask_corroborated;
                cr_summary.fix_unchecked += c.fix_unchecked;
                cr_summary.checked_total += c.checked_count;
                cr_summary.check_batches += c.check_batches;
                cr_summary.check_batch_failures += c.check_batch_failures;
                cr_summary.reading_checked += c.reading_checked_count;
                cr_summary.reading_open += c.reading_open_count;
                cr_summary.reading_batch_failures += c.reading_batch_failures;
                cr_summary.harm_serious += c.harm_serious_count;
                cr_summary.harm_limited += c.harm_limited_count;
                cr_summary.harm_unrated += c.harm_unrated_count;
                cr_summary.quote_total += c.quote_total;
                cr_summary.quote_found += c.quote_found_count;
                cr_summary.passage_total += c.passage_total;
                cr_summary.passage_found += c.passage_found_count;
                cr_summary.ask_stated_intent += c.ask_stated_intent;
                cr_summary.ask_open_reading += c.ask_open_reading;
                cr_summary.ask_new_path += c.ask_new_path;
                for (k, v) in &c.withheld_by_reason {
                    *cr_summary.withheld_by_reason.entry(k.clone()).or_default() += *v;
                }
                for (k, v) in &c.severity_shown {
                    *cr_summary.severity_shown.entry(k.clone()).or_default() += *v;
                }
                for (k, v) in &c.consequence_shown {
                    *cr_summary.consequence_shown.entry(k.clone()).or_default() += *v;
                }
                cr_summary.security_shown += c.security_shown;
                cr_summary.grounded_shown += c.grounded_shown;
                cr_summary.ungrounded_shown += c.ungrounded_shown;

                let branch_key = (c.worktree.clone(), c.base.clone());
                let cur_lines = c.additions.saturating_add(c.deletions);
                if let Some((prev_fix, prev_lines, prev_files)) = last_review_by_branch
                    .insert(branch_key, (c.fix_count, cur_lines, c.files_changed))
                    && prev_fix > 0
                {
                    cr_summary.repeat_reviews.repeat_pairs += 1;
                    cr_summary.repeat_reviews.fix_before_total += prev_fix;
                    cr_summary.repeat_reviews.fix_after_total += c.fix_count;
                    if c.fix_count == 0 {
                        cr_summary.repeat_reviews.clean_after_fix += 1;
                    }
                    cr_summary.repeat_reviews.total_line_delta +=
                        (cur_lines as i64) - (prev_lines as i64);
                    cr_summary.repeat_reviews.total_file_delta +=
                        (c.files_changed as i64) - (prev_files as i64);
                }
            }
            ReviewTelemetryEvent::ChangeReviewFailed { worktree, error_kind, .. } => {
                if !worktree.is_empty() {
                    distinct_worktrees.insert(worktree.clone());
                }
                cr_summary.runs_failed += 1;
                *cr_summary.failure_error_kinds.entry(error_kind.clone()).or_default() += 1;
            }
            ReviewTelemetryEvent::ChangeReviewPageOpened { worktree, source, .. } => {
                if !worktree.is_empty() {
                    distinct_worktrees.insert(worktree.clone());
                }
                *cr_summary.page_opens.entry(source.clone()).or_default() += 1;
            }
        }
    }

    pr_summary.distinct_prs = distinct_prs.len();
    pr_summary.diff_load_latency = LatencyStats::from_samples(diff_load_samples);
    pr_summary.guide_build_latency = LatencyStats::from_samples(guide_build_samples);
    pr_summary.inline_ask_latency = LatencyStats::from_samples(inline_ask_samples);

    cr_summary.distinct_worktrees = distinct_worktrees.len();
    cr_summary.total_latency = LatencyStats::from_samples(cr_total_samples);
    cr_summary.reviewers_latency = LatencyStats::from_samples(cr_reviewers_samples);
    cr_summary.pairing_latency = LatencyStats::from_samples(cr_pairing_samples);
    cr_summary.check_latency = LatencyStats::from_samples(cr_check_samples);
    cr_summary.reading_latency = LatencyStats::from_samples(cr_reading_samples);
    cr_summary.harm_latency = LatencyStats::from_samples(cr_harm_samples);
    for (agent, samples) in agent_latencies {
        if let Some(stat) = cr_summary.reviewers_by_agent.get_mut(&agent) {
            stat.latency = LatencyStats::from_samples(samples);
        }
    }

    ReviewStatsBundle {
        schema_version: EXPORT_SCHEMA_VERSION,
        tempest_version: env!("CARGO_PKG_VERSION").to_owned(),
        exported_at: time::iso8601(time::now_ms()),
        redacted: redact_names,
        event_count: events.len(),
        pr_review: pr_summary,
        change_review: cr_summary,
        notes,
        events,
    }
}

fn normalize_agent_name(raw: &str) -> String {
    let trimmed = raw.trim();
    for suffix in [" 1", " 2"] {
        if let Some(prefix) = trimmed.strip_suffix(suffix) {
            return prefix.to_owned();
        }
    }
    trimmed.to_owned()
}

/// Build a [`ReviewStatsBundle`] by reading the telemetry log at `path`.
pub fn build_bundle(path: &Path, redact_names: bool) -> ReviewStatsBundle {
    let events = read_events(path);
    build_bundle_from_events(&events, redact_names)
}

fn format_duration_short(ms: u64) -> String {
    if ms >= 60_000 {
        format!("{:.1}m", ms as f64 / 60_000.0)
    } else if ms >= 1_000 {
        format!("{:.1}s", ms as f64 / 1_000.0)
    } else {
        format!("{ms}ms")
    }
}

fn pct(part: usize, whole: usize) -> f64 {
    if whole == 0 { 0.0 } else { (part as f64 / whole as f64) * 100.0 }
}

/// Render a [`ReviewStatsBundle`] as a concise, information-dense Markdown
/// debrief ready to paste or attach to a Tempest agent session.
pub fn format_bundle_markdown(bundle: &ReviewStatsBundle) -> String {
    if bundle.event_count == 0 {
        return "No PR Review or Change Review statistics recorded yet.".to_owned();
    }

    let mut out = String::new();
    let _ = writeln!(out, "# Tempest Review Statistics Debrief\n");
    let _ = writeln!(
        out,
        "- Tempest: v{} · Exported: {} · Redacted: {} · Events: {}\n",
        bundle.tempest_version,
        bundle.exported_at,
        if bundle.redacted { "yes" } else { "no" },
        bundle.event_count,
    );

    let pr = &bundle.pr_review;
    let has_pr = pr.prs_opened > 0
        || pr.dwell_events > 0
        || pr.viewed_toggles > 0
        || pr.interdiffs_acknowledged > 0
        || pr.editor_opens > 0
        || pr.guides_built > 0
        || pr.guides_failed > 0
        || pr.inline_asks > 0
        || pr.helpful_ratings + pr.unhelpful_ratings > 0
        || !pr.post_pass_reveals.is_empty()
        || pr.quizzes_completed > 0
        || pr.comments_posted > 0
        || pr.reviews_submitted > 0
        || pr.checks_panel_opens > 0
        || pr.check_fixes_sent > 0;

    if has_pr {
        let _ = writeln!(out, "## PR Review\n");
        let avg_dwell_s = if pr.dwell_events > 0 {
            (pr.dwell_total_ms as f64 / pr.dwell_events as f64) / 1000.0
        } else {
            0.0
        };
        let reduced_pct = if pr.total_lines > 0 {
            ((pr.total_lines.saturating_sub(pr.logic_lines)) as f64 / pr.total_lines as f64) * 100.0
        } else {
            0.0
        };
        let _ = writeln!(
            out,
            "- PRs inspected: {} ({} distinct)",
            pr.prs_opened,
            pr.distinct_prs.max(usize::from(pr.prs_opened > 0)),
        );
        let _ = writeln!(
            out,
            "- Lines: {} logic / {} total ({reduced_pct:.0}% mechanical or pure-move folded; {} mechanical, {} pure-move of {} files)",
            pr.logic_lines, pr.total_lines, pr.mechanical_files, pr.pure_move_files, pr.total_files,
        );
        if let Some(lat) = &pr.diff_load_latency {
            let _ = writeln!(
                out,
                "- Diff load latency: p50 {}, p95 {}, max {} ({} loads)",
                format_duration_short(lat.p50_ms),
                format_duration_short(lat.p95_ms),
                format_duration_short(lat.max_ms),
                lat.count,
            );
        }
        let _ = writeln!(
            out,
            "- File dwell: {} visits, {avg_dwell_s:.1}s avg, {:.1}m total",
            pr.dwell_events,
            pr.dwell_total_ms as f64 / 60_000.0,
        );
        if !pr.dwell_by_category_ms.is_empty() {
            let parts: Vec<String> = pr
                .dwell_by_category_ms
                .iter()
                .map(|(cat, ms)| format!("{cat} {}", format_duration_short(*ms)))
                .collect();
            let _ = writeln!(out, "- Dwell by file category: {}", parts.join(" · "));
        }
        let _ = writeln!(
            out,
            "- Actions: {} viewed toggles · {} interdiffs caught up · {} editor jumps · {} thread resolves",
            pr.viewed_toggles,
            pr.interdiffs_acknowledged,
            pr.editor_opens,
            pr.threads_resolved_toggled,
        );
        if pr.reviews_submitted
            + pr.review_submit_failures
            + pr.comments_posted
            + pr.comment_failures
            > 0
        {
            let events_str = if pr.reviews_by_event.is_empty() {
                String::new()
            } else {
                let parts: Vec<String> =
                    pr.reviews_by_event.iter().map(|(k, v)| format!("{k}: {v}")).collect();
                format!(" ({})", parts.join(", "))
            };
            let _ = writeln!(
                out,
                "- Reviews & comments: {} reviews submitted{events_str} ({} failed) · {} inline comments/replies ({} failed)",
                pr.reviews_submitted,
                pr.review_submit_failures,
                pr.comments_posted,
                pr.comment_failures,
            );
        }
        if pr.checks_panel_opens + pr.check_fixes_sent + pr.checks_reruns_requested > 0 {
            let _ = writeln!(
                out,
                "- Checks: {} panel opens · {} fix prompts sent to agent · {} failed-run reruns",
                pr.checks_panel_opens, pr.check_fixes_sent, pr.checks_reruns_requested,
            );
        }

        let has_workbench = pr.guides_built
            + pr.guides_failed
            + pr.inline_asks
            + pr.helpful_ratings
            + pr.unhelpful_ratings
            + pr.quizzes_completed
            + pr.critique_added_to_review
            + pr.sidebar_switches_to_all_with_guide
            > 0
            || !pr.post_pass_reveals.is_empty();
        if has_workbench {
            let grounded_pct = pct(
                pr.guide_grounded_claims,
                pr.guide_grounded_claims + pr.guide_ungrounded_claims,
            );
            let quiz_pct = pct(pr.quiz_correct, pr.quiz_total);
            let reveals_total: usize = pr.post_pass_reveals.values().sum();
            let _ = writeln!(
                out,
                "- Guides: {} built ({} incremental, {} failed; {} grounded / {} ungrounded claims, {grounded_pct:.0}% grounded; {} unplaced hunks added; {} quotes rejected; {} unexplained files)",
                pr.guides_built,
                pr.guides_incremental,
                pr.guides_failed,
                pr.guide_grounded_claims,
                pr.guide_ungrounded_claims,
                pr.guide_unplaced_hunks,
                pr.guide_rejected_quotes,
                pr.guide_unexplained_files,
            );
            if pr.cached_guide_hits + pr.cached_guide_misses > 0 {
                let _ = writeln!(
                    out,
                    "- Guide cache: {} hits / {} misses ({:.0}% hit rate)",
                    pr.cached_guide_hits,
                    pr.cached_guide_misses,
                    pct(pr.cached_guide_hits, pr.cached_guide_hits + pr.cached_guide_misses),
                );
            }
            if let Some(lat) = &pr.guide_build_latency {
                let _ = writeln!(
                    out,
                    "- Guide build latency: p50 {}, p95 {}, max {}",
                    format_duration_short(lat.p50_ms),
                    format_duration_short(lat.p95_ms),
                    format_duration_short(lat.max_ms),
                );
            }
            if !pr.guide_error_kinds.is_empty() {
                let parts: Vec<String> =
                    pr.guide_error_kinds.iter().map(|(k, v)| format!("{k}: {v}")).collect();
                let _ = writeln!(out, "- Guide errors: {}", parts.join(", "));
            }
            if pr.sidebar_switches_to_all_with_guide + pr.sidebar_switches_to_guided > 0 {
                let _ = writeln!(
                    out,
                    "- Guided sidebar: {} switches to Guided · {} switches to All Files while guide loaded",
                    pr.sidebar_switches_to_guided, pr.sidebar_switches_to_all_with_guide,
                );
            }
            let _ = writeln!(
                out,
                "- Inline asks: {} asked ({} answered, {} failed; {} pinned, {} drafted into comments)",
                pr.inline_asks,
                pr.inline_asks_succeeded,
                pr.inline_asks_failed,
                pr.ask_pinned,
                pr.ask_drafted_comment,
            );
            if let Some(lat) = &pr.inline_ask_latency {
                let _ = writeln!(
                    out,
                    "- Inline ask latency: p50 {}, p95 {}",
                    format_duration_short(lat.p50_ms),
                    format_duration_short(lat.p95_ms),
                );
            }
            let _ = writeln!(
                out,
                "- Block ratings: {} helpful · {} not helpful",
                pr.helpful_ratings, pr.unhelpful_ratings,
            );
            let _ = writeln!(
                out,
                "- Post-pass reveals: {} · Critique findings added to review: {} (of {} generated)",
                reveals_total, pr.critique_added_to_review, pr.guide_critique_findings,
            );
            let _ = writeln!(
                out,
                "- Quizzes: {} completed, {}/{} correct ({quiz_pct:.0}%)",
                pr.quizzes_completed, pr.quiz_correct, pr.quiz_total,
            );
            if !pr.ratings_by_block_kind.is_empty() {
                let _ = writeln!(out, "\n### Block ratings");
                for (kind, counts) in &pr.ratings_by_block_kind {
                    let _ = writeln!(
                        out,
                        "- {kind}: {} helpful · {} not helpful",
                        counts.helpful, counts.not_helpful
                    );
                }
            }
        }
        if !pr.diff_option_toggles.is_empty() {
            let parts: Vec<String> =
                pr.diff_option_toggles.iter().map(|(k, v)| format!("{k}: {v}")).collect();
            let _ = writeln!(out, "- Diff view toggles: {}", parts.join(" · "));
        }
        out.push('\n');
    }

    let cr = &bundle.change_review;
    let has_cr = cr.runs_completed > 0 || cr.runs_failed > 0 || !cr.page_opens.is_empty();
    if has_cr {
        let _ = writeln!(out, "## Change Review\n");
        let clean_pct = pct(cr.clean_runs, cr.runs_completed);
        let req_pct = pct(cr.runs_with_request, cr.runs_completed);
        let sources: Vec<String> =
            cr.runs_by_source.iter().map(|(k, v)| format!("{k}: {v}")).collect();
        let sources_str =
            if sources.is_empty() { String::new() } else { format!(" ({})", sources.join(", ")) };
        let _ = writeln!(
            out,
            "- Runs: {} completed{sources_str}, {} failed · {} distinct worktrees · {} clean ({clean_pct:.0}%) · {} with request ({req_pct:.0}%, {} truncated)",
            cr.runs_completed,
            cr.runs_failed,
            cr.distinct_worktrees,
            cr.clean_runs,
            cr.runs_with_request,
            cr.request_truncated_runs,
        );
        if let Some(lat) = &cr.total_latency {
            let _ = writeln!(
                out,
                "- Total latency: p50 {}, p95 {}, max {}",
                format_duration_short(lat.p50_ms),
                format_duration_short(lat.p95_ms),
                format_duration_short(lat.max_ms),
            );
        }
        let stage_parts: Vec<String> = [
            ("reviewers", &cr.reviewers_latency),
            ("pairing", &cr.pairing_latency),
            ("check", &cr.check_latency),
            ("reading", &cr.reading_latency),
            ("harm", &cr.harm_latency),
        ]
        .into_iter()
        .filter_map(|(name, lat)| {
            lat.as_ref().map(|l| format!("{name} p50 {}", format_duration_short(l.p50_ms)))
        })
        .collect();
        if !stage_parts.is_empty() {
            let _ = writeln!(out, "- Stage latencies: {}", stage_parts.join(" · "));
        }
        let total_findings = cr.fix_total + cr.ask_total + cr.withheld_total;
        let _ = writeln!(
            out,
            "- Findings ({total_findings} assessed): {} Fix ({} corroborated, {} unchecked) · {} Ask first ({} corroborated) · {} Withheld",
            cr.fix_total,
            cr.fix_corroborated,
            cr.fix_unchecked,
            cr.ask_total,
            cr.ask_corroborated,
            cr.withheld_total,
        );
        if cr.ask_total > 0 {
            let _ = writeln!(
                out,
                "- Ask-first reasons: {} stated intent · {} open reading · {} older-code new path · Harm: {} serious / {} limited / {} unrated",
                cr.ask_stated_intent,
                cr.ask_open_reading,
                cr.ask_new_path,
                cr.harm_serious,
                cr.harm_limited,
                cr.harm_unrated,
            );
        }
        if !cr.withheld_by_reason.is_empty() {
            let parts: Vec<String> =
                cr.withheld_by_reason.iter().map(|(k, v)| format!("{k}: {v}")).collect();
            let _ = writeln!(out, "- Withheld breakdown: {}", parts.join(" · "));
        }
        if cr.checked_total > 0 || cr.check_batches > 0 {
            let _ = writeln!(
                out,
                "- Checker health: {} findings checked ({} batches, {} failed) · reading check {} ({} open, {} batch failures) · intent quotes verified {}/{} ({:.0}%) · reading quotes verified {}/{} ({:.0}%)",
                cr.checked_total,
                cr.check_batches,
                cr.check_batch_failures,
                cr.reading_checked,
                cr.reading_open,
                cr.reading_batch_failures,
                cr.quote_found,
                cr.quote_total,
                pct(cr.quote_found, cr.quote_total),
                cr.passage_found,
                cr.passage_total,
                pct(cr.passage_found, cr.passage_total),
            );
        }
        if cr.grounded_shown + cr.ungrounded_shown > 0 {
            let _ = writeln!(
                out,
                "- Shown evidence grounding: {}/{} ({:.0}%) · security findings shown: {}",
                cr.grounded_shown,
                cr.grounded_shown + cr.ungrounded_shown,
                pct(cr.grounded_shown, cr.grounded_shown + cr.ungrounded_shown),
                cr.security_shown,
            );
        }
        if cr.focused_runs > 0 {
            let _ = writeln!(
                out,
                "- Focused pass: {} runs ({} failed) · {} reported → {} Fix, {} Ask, {} Withheld",
                cr.focused_runs,
                cr.focused_failures,
                cr.focused_reported,
                cr.focused_reaching_fix,
                cr.focused_reaching_ask,
                cr.focused_withheld,
            );
        }
        if !cr.pairing_modes.is_empty() {
            let parts: Vec<String> =
                cr.pairing_modes.iter().map(|(k, v)| format!("{k}: {v}")).collect();
            let _ = writeln!(
                out,
                "- Pairing: {} ({} pairs matched)",
                parts.join(" · "),
                cr.total_pairs_found,
            );
        }
        if !cr.reviewers_by_agent.is_empty() {
            let _ = writeln!(out, "\n### Reviewers by agent");
            for (agent, stat) in &cr.reviewers_by_agent {
                let lat = stat
                    .latency
                    .as_ref()
                    .map(|l| format!(", p50 {}", format_duration_short(l.p50_ms)))
                    .unwrap_or_default();
                let _ = writeln!(
                    out,
                    "- {agent}: {} runs, {} failed, {} findings reported{lat}",
                    stat.runs, stat.failures, stat.total_reported,
                );
            }
        }
        if !cr.consequence_shown.is_empty() {
            let parts: Vec<String> =
                cr.consequence_shown.iter().map(|(k, v)| format!("{k}: {v}")).collect();
            let _ = writeln!(out, "- Shown consequences: {}", parts.join(" · "));
        }
        if cr.repeat_reviews.repeat_pairs > 0 {
            let rr = &cr.repeat_reviews;
            let avg_line_delta = rr.total_line_delta as f64 / rr.repeat_pairs as f64;
            let _ = writeln!(
                out,
                "- Repeat reviews after Fix: {} pairs · Fix count {} → {} ({} became clean) · avg diff growth {:+.1} lines ({:+} files total)",
                rr.repeat_pairs,
                rr.fix_before_total,
                rr.fix_after_total,
                rr.clean_after_fix,
                avg_line_delta,
                rr.total_file_delta,
            );
        }
        if !cr.failure_error_kinds.is_empty() {
            let parts: Vec<String> =
                cr.failure_error_kinds.iter().map(|(k, v)| format!("{k}: {v}")).collect();
            let _ = writeln!(out, "- Run failures: {}", parts.join(", "));
        }
        out.push('\n');
    }

    if !bundle.notes.is_empty() {
        let _ = writeln!(out, "## Notes");
        for entry in &bundle.notes {
            let _ = writeln!(out, "- **{}:** {}", entry.pr, entry.note);
        }
        out.push('\n');
    }

    let _ = writeln!(
        out,
        "## Prompts for a Tempest Improvement Session\n\
         - Which guide blocks or verification checks have the lowest helpfulness or grounding rates, and how can `tempest-core/src/pr/understanding.rs` improve them?\n\
         - Where are reviewers spending dwell time, jumping to an editor, or switching out of Guided mode?\n\
         - In Change Review, which stages dominate latency, how often do checkers/pairers fall back or fail quote verification, and does fixing findings grow diffs unnecessarily?"
    );

    out
}

/// Summarize local JSONL telemetry into a pasteable Markdown debrief.
///
/// When `redact_names` is true, repository slugs, PR numbers, worktree paths,
/// file paths, commit SHAs, and review IDs are replaced with anonymous labels.
pub fn summarize_telemetry_markdown(path: &Path, redact_names: bool) -> String {
    let bundle = build_bundle(path, redact_names);
    format_bundle_markdown(&bundle)
}

/// Write a self-contained JSON statistics bundle and companion Markdown debrief.
///
/// When `output_path` is `None`, saves privately (`0700` dir, `0600` files)
/// under `<data>/review-stats-exports/tempest-review-stats-<timestamp>.{json,md}`.
/// When `output_path` is `Some`, writes the JSON bundle to that path and the
/// companion Markdown file beside it (with `.md` extension).
pub fn export_bundle_files(
    paths: &Paths,
    output_path: Option<&Path>,
    redact_names: bool,
) -> Result<ExportedStats, String> {
    let bundle = build_bundle(&paths.review_telemetry_file(), redact_names);
    let json_bytes = serde_json::to_vec_pretty(&bundle)
        .map_err(|e| format!("Could not serialize review statistics: {e}"))?;
    let markdown = format_bundle_markdown(&bundle);

    let (json_path, markdown_path) = match output_path {
        Some(target) => {
            let json_path = target.to_path_buf();
            let markdown_path = target.with_extension("md");
            write_atomic(&json_path, &json_bytes)
                .map_err(|e| format!("Could not write {}: {e}", json_path.display()))?;
            write_atomic(&markdown_path, markdown.as_bytes())
                .map_err(|e| format!("Could not write {}: {e}", markdown_path.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&json_path, fs::Permissions::from_mode(0o600));
                let _ = fs::set_permissions(&markdown_path, fs::Permissions::from_mode(0o600));
            }
            (json_path, markdown_path)
        }
        None => {
            let stamp = export_timestamp_slug(time::now_ms());
            let json_name = format!("tempest-review-stats-{stamp}.json");
            let md_name = format!("tempest-review-stats-{stamp}.md");
            let json_path =
                write_atomic_private_under(paths.root(), &[EXPORTS_DIR], &json_name, &json_bytes)
                    .map_err(|e| format!("Could not write exported statistics: {e}"))?;
            let markdown_path = write_atomic_private_under(
                paths.root(),
                &[EXPORTS_DIR],
                &md_name,
                markdown.as_bytes(),
            )
            .map_err(|e| format!("Could not write exported summary: {e}"))?;
            (json_path, markdown_path)
        }
    };

    Ok(ExportedStats {
        json_path,
        markdown_path,
        event_count: bundle.event_count,
        redacted: bundle.redacted,
    })
}

fn export_timestamp_slug(ms: u64) -> String {
    let iso = time::iso8601(ms);
    let compact: String = iso.chars().filter(char::is_ascii_alphanumeric).collect();
    if compact.is_empty() { format!("{ms}") } else { compact }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_change_review(
        id: &str,
        worktree: &str,
        base: &str,
        head: &str,
        fix_count: usize,
        additions: usize,
        ts_ms: u64,
    ) -> ReviewTelemetryEvent {
        let mut withheld = BTreeMap::new();
        withheld.insert("minor".to_owned(), 2);
        withheld.insert("beside_change".to_owned(), 1);
        let mut severity = BTreeMap::new();
        severity.insert("major".to_owned(), fix_count + 1);
        let mut consequence = BTreeMap::new();
        consequence.insert("wrong_result".to_owned(), fix_count);
        ReviewTelemetryEvent::ChangeReviewCompleted(Box::new(ChangeReviewCompletedEvent {
            review_id: id.to_owned(),
            worktree: worktree.to_owned(),
            base: base.to_owned(),
            head: head.to_owned(),
            source: ReviewSource::Mcp,
            has_request: true,
            request_truncated: false,
            files_changed: 4,
            additions,
            deletions: 10,
            untracked_files: 0,
            total_duration_ms: 90_000,
            reviewers_duration_ms: 55_000,
            pairing_duration_ms: 8_000,
            check_duration_ms: 15_000,
            reading_duration_ms: 7_000,
            harm_duration_ms: 5_000,
            reviewers: vec![
                ChangeReviewerStat {
                    agent: "Claude".to_owned(),
                    reported: 4,
                    duration_ms: 48_000,
                    succeeded: true,
                    error_kind: None,
                },
                ChangeReviewerStat {
                    agent: "Codex".to_owned(),
                    reported: 5,
                    duration_ms: 55_000,
                    succeeded: true,
                    error_kind: None,
                },
            ],
            focused: Some(FocusedPassStat {
                agent: "Codex".to_owned(),
                reported: 2,
                duration_ms: 40_000,
                succeeded: true,
                error_kind: None,
                reaching_fix: 1,
                reaching_ask: 0,
                withheld: 1,
            }),
            pairing_mode: "model".to_owned(),
            pairs_found: 2,
            checker_agent: Some("Claude".to_owned()),
            fix_count,
            ask_count: 1,
            withheld_count: 3,
            fix_corroborated: fix_count.min(1),
            ask_corroborated: 0,
            fix_unchecked: 0,
            checked_count: fix_count + 1,
            check_batches: 1,
            check_batch_failures: 0,
            reading_checked_count: fix_count,
            reading_open_count: 1,
            reading_batch_failures: 0,
            harm_serious_count: 1,
            harm_limited_count: 0,
            harm_unrated_count: 0,
            quote_total: 1,
            quote_found_count: 1,
            passage_total: 1,
            passage_found_count: 1,
            ask_stated_intent: 0,
            ask_open_reading: 1,
            ask_new_path: 0,
            withheld_by_reason: withheld,
            severity_shown: severity,
            consequence_shown: consequence,
            security_shown: 1,
            grounded_shown: fix_count + 1,
            ungrounded_shown: 0,
            ts_ms,
        }))
    }

    #[test]
    fn redaction_strips_all_repo_worktree_file_sha_and_review_identifiers() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let events = vec![
            ReviewTelemetryEvent::PrOpened {
                pr: "SecretCorp/billing-engine#42".into(),
                head_oid: "deadbeef1234567890".into(),
                file_count: 5,
                logic_lines: 120,
                total_lines: 300,
                mechanical_files: 2,
                pure_move_files: 1,
                diff_load_ms: Some(420),
                cached_guide_hit: Some(true),
                ts_ms: 1000,
            },
            ReviewTelemetryEvent::FileDwell {
                pr: "SecretCorp/billing-engine#42".into(),
                path: "src/secret_pricing/charge_card.rs".into(),
                duration_ms: 12_000,
                file_category: Some("logic".into()),
                ts_ms: 2000,
            },
            ReviewTelemetryEvent::GuideBuilt {
                pr: "SecretCorp/billing-engine#42".into(),
                head_oid: "deadbeef1234567890".into(),
                agent: "Claude".into(),
                chapters: 3,
                grounded: 9,
                ungrounded: 1,
                duration_ms: Some(32_000),
                incremental: false,
                unplaced_hunks: 1,
                rejected_quotes: 2,
                unexplained_files: 1,
                has_diagram: true,
                critique_count: 4,
                quiz_count: 3,
                ts_ms: 3000,
            },
            ReviewTelemetryEvent::CritiqueAddedToReview {
                pr: "SecretCorp/billing-engine#42".into(),
                severity: "major".into(),
                grounded: true,
                destination: "inline".into(),
                ts_ms: 3500,
            },
            sample_change_review(
                "cr-secret-1",
                "/Users/alice/work/SecretCorp-worktree",
                "aaaa1111bbbb2222",
                "cccc3333dddd4444",
                3,
                100,
                4000,
            ),
            sample_change_review(
                "cr-secret-2",
                "/Users/alice/work/SecretCorp-worktree",
                "aaaa1111bbbb2222",
                "eeee5555ffff6666",
                0,
                118,
                5000,
            ),
        ];
        for event in &events {
            append_telemetry(&paths, event).unwrap();
        }

        let exported = export_bundle_files(&paths, None, true).unwrap();
        assert!(exported.redacted);
        assert_eq!(exported.event_count, events.len());
        let json_text = fs::read_to_string(&exported.json_path).unwrap();
        let md_text = fs::read_to_string(&exported.markdown_path).unwrap();

        for secret in [
            "SecretCorp",
            "billing-engine",
            "secret_pricing",
            "charge_card",
            "deadbeef",
            "alice",
            "aaaa1111",
            "cccc3333",
            "cr-secret-1",
        ] {
            assert!(!json_text.contains(secret), "JSON leaked {secret}: {json_text}");
            assert!(!md_text.contains(secret), "Markdown leaked {secret}: {md_text}");
        }
        // File extension is preserved for language analysis.
        assert!(json_text.contains("file-1.rs"), "{json_text}");
        // Repeat review fix loop & diff growth are computed.
        let bundle: ReviewStatsBundle = serde_json::from_str(&json_text).unwrap();
        assert_eq!(bundle.change_review.runs_completed, 2);
        assert_eq!(bundle.change_review.repeat_reviews.repeat_pairs, 1);
        assert_eq!(bundle.change_review.repeat_reviews.fix_before_total, 3);
        assert_eq!(bundle.change_review.repeat_reviews.fix_after_total, 0);
        assert_eq!(bundle.change_review.repeat_reviews.clean_after_fix, 1);
        assert_eq!(bundle.change_review.repeat_reviews.total_line_delta, 18);
        assert_eq!(bundle.pr_review.critique_added_to_review, 1);
        assert!(md_text.contains("## PR Review"));
        assert!(md_text.contains("## Change Review"));
        assert!(md_text.contains("Repeat reviews after Fix: 1 pairs"));
    }

    #[test]
    fn redacted_export_pseudonymizes_custom_local_omlx_model_ids() {
        let mut redactor = Redactor::new(true);
        let mk = |checker_agent: Option<&str>| {
            ReviewTelemetryEvent::ChangeReviewCompleted(Box::new(ChangeReviewCompletedEvent {
                review_id: "cr-1".into(),
                worktree: "/Users/alice/repo".into(),
                base: "aaaa".into(),
                head: "bbbb".into(),
                source: ReviewSource::Cli,
                has_request: false,
                request_truncated: false,
                files_changed: 1,
                additions: 1,
                deletions: 0,
                untracked_files: 0,
                total_duration_ms: 100,
                reviewers_duration_ms: 50,
                pairing_duration_ms: 10,
                check_duration_ms: 20,
                reading_duration_ms: 10,
                harm_duration_ms: 10,
                reviewers: vec![],
                focused: None,
                pairing_mode: "model".into(),
                pairs_found: 0,
                checker_agent: checker_agent.map(str::to_owned),
                fix_count: 0,
                ask_count: 0,
                withheld_count: 0,
                fix_corroborated: 0,
                ask_corroborated: 0,
                fix_unchecked: 0,
                checked_count: 0,
                check_batches: 0,
                check_batch_failures: 0,
                reading_checked_count: 0,
                reading_open_count: 0,
                reading_batch_failures: 0,
                harm_serious_count: 0,
                harm_limited_count: 0,
                harm_unrated_count: 0,
                quote_total: 0,
                quote_found_count: 0,
                passage_total: 0,
                passage_found_count: 0,
                ask_stated_intent: 0,
                ask_open_reading: 0,
                ask_new_path: 0,
                withheld_by_reason: BTreeMap::new(),
                severity_shown: BTreeMap::new(),
                consequence_shown: BTreeMap::new(),
                security_shown: 0,
                grounded_shown: 0,
                ungrounded_shown: 0,
                ts_ms: 1,
            }))
        };

        let private_model = mk(Some("oMLX (/Users/alice/private-project/models/Q)"));
        let redacted = redactor.apply(&private_model);
        let serialized = serde_json::to_string(&redacted).unwrap();
        assert!(!serialized.contains("alice"), "{serialized}");
        assert!(!serialized.contains("private-project"), "{serialized}");
        assert!(serialized.contains("oMLX (model-1)"), "{serialized}");

        // Same custom model gets the same pseudonym; default model and built-in agents stay readable.
        let again = serde_json::to_string(&redactor.apply(&private_model)).unwrap();
        assert!(again.contains("oMLX (model-1)"), "{again}");

        // Mixed local + paid checker label also redacts the custom model ID cleanly.
        let mixed = mk(Some("oMLX (/Users/alice/private-project/models/Q) + Claude"));
        let mixed_redacted = serde_json::to_string(&redactor.apply(&mixed)).unwrap();
        assert!(!mixed_redacted.contains("alice"), "{mixed_redacted}");
        assert!(mixed_redacted.contains("oMLX (model-1) + Claude"), "{mixed_redacted}");

        // Model paths containing ')' must still be completely redacted (both standalone and mixed).
        let paren_model = mk(Some("oMLX (/Users/alice/proj(1)/secret-model)"));
        let paren_redacted = serde_json::to_string(&redactor.apply(&paren_model)).unwrap();
        assert!(!paren_redacted.contains("alice"), "{paren_redacted}");
        assert!(!paren_redacted.contains("secret-model"), "{paren_redacted}");
        assert!(paren_redacted.contains("oMLX (model-2)"), "{paren_redacted}");

        let paren_mixed = mk(Some("oMLX (/Users/alice/proj(1)/secret-model) + Claude"));
        let paren_mixed_redacted = serde_json::to_string(&redactor.apply(&paren_mixed)).unwrap();
        assert!(!paren_mixed_redacted.contains("alice"), "{paren_mixed_redacted}");
        assert!(!paren_mixed_redacted.contains("secret-model"), "{paren_mixed_redacted}");
        assert!(paren_mixed_redacted.contains("oMLX (model-2) + Claude"), "{paren_mixed_redacted}");

        let default_model =
            mk(Some(&format!("oMLX ({})", crate::config::DEFAULT_CHANGE_REVIEW_OMLX_MODEL)));
        assert!(
            serde_json::to_string(&redactor.apply(&default_model))
                .unwrap()
                .contains(crate::config::DEFAULT_CHANGE_REVIEW_OMLX_MODEL)
        );
        let paid = mk(Some("Claude"));
        assert!(serde_json::to_string(&redactor.apply(&paid)).unwrap().contains("Claude"));

        // Unredacted exports keep the original model ID intact.
        let mut raw = Redactor::new(false);
        assert!(
            serde_json::to_string(&raw.apply(&private_model))
                .unwrap()
                .contains("/Users/alice/private-project/models/Q")
        );
    }

    #[test]
    fn legacy_jsonl_lines_remain_readable_and_rotation_preserves_history() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("review-telemetry.jsonl");
        // Write a pre-TEM-12 PrOpened line without the new optional fields.
        let legacy = r#"{"kind":"pr_opened","pr":"acme/app#1","head_oid":"abc","file_count":2,"logic_lines":10,"total_lines":20,"ts_ms":100}"#;
        fs::write(&log, format!("{legacy}\n")).unwrap();

        // Force rotation with a tiny limit.
        let next = ReviewTelemetryEvent::ReviewSubmitted {
            pr: "acme/app#1".into(),
            event: "approve".into(),
            pending_comments: 2,
            has_body: true,
            duration_ms: 900,
            succeeded: true,
            ts_ms: 200,
        };
        append_telemetry_to_with_limit(&log, &next, 120).unwrap();
        assert!(rotated_path(&log).exists(), "should rotate to .1");

        let all = read_events(&log);
        assert_eq!(all.len(), 2);
        assert!(matches!(all[0], ReviewTelemetryEvent::PrOpened { .. }));
        assert!(matches!(all[1], ReviewTelemetryEvent::ReviewSubmitted { .. }));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&log).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "telemetry log must be user-readable only");
        }
    }

    #[test]
    fn clear_and_status_report_accurate_counts() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let empty = status(&paths, false);
        assert!(!empty.enabled);
        assert_eq!(empty.event_count, 0);

        append_telemetry(
            &paths,
            &ReviewTelemetryEvent::ChecksPanelOpened {
                pr: "o/r#1".into(),
                total: 4,
                failing: 1,
                pending: 0,
                passing: 3,
                ts_ms: 1,
            },
        )
        .unwrap();
        append_telemetry(
            &paths,
            &ReviewTelemetryEvent::ChangeReviewFailed {
                worktree: "/w".into(),
                source: ReviewSource::Cli,
                duration_ms: 500,
                error_kind: classify_error("There is nothing to review: no changes"),
                ts_ms: 2,
            },
        )
        .unwrap();

        let populated = status(&paths, true);
        assert!(populated.enabled);
        assert_eq!(populated.event_count, 2);
        assert_eq!(populated.pr_review_events, 1);
        assert_eq!(populated.change_review_events, 1);
        assert!(populated.size_bytes > 0);

        assert!(clear_telemetry(&paths).unwrap());
        assert_eq!(status(&paths, true).event_count, 0);
        assert!(!clear_telemetry(&paths).unwrap());
    }
}
