//! Opt-in shadow second opinion for Change Review follow-ups.
//!
//! Pure leaf module (no imports from other `tempest-core` modules so it cannot
//! enlarge internal dependency cycles or cross module boundaries). Handles
//! strict response parsing, failure classification, private symlink-safe JSONL
//! persistence, owner-decision reconciliation, and summary formatting.
//!
//! Off by default (`changeReviewSecondOpinion: true` in `config.json`).
//! Never stores source code, file paths, prompts, requests, ticket references,
//! or raw model responses, and never alters visible reports, ordering, saved
//! decisions, or instructions to fixing agents.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Schema version for `change-review-second-opinion.jsonl` records.
pub const SCHEMA_VERSION: u32 = 1;
/// Agent CLI name used for the shadow second opinion. Never falls back.
pub const SECOND_OPINION_AGENT_NAME: &str = "codex";
/// Model pinned for the shadow second opinion trial.
pub const SECOND_OPINION_MODEL: &str = "gpt-6.1-terra";
/// Reasoning effort pinned for the shadow second opinion trial.
pub const SECOND_OPINION_EFFORT: &str = "medium";
/// Maximum size of `change-review-second-opinion.jsonl` before rotating to `.1`.
pub const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;

/// What the shadow second opinion proposes for an eligible Follow-up.
/// Both raw `Fix` and raw `Ask` map to `WouldAsk`; negative decisions stay
/// `KeepFollowUp`. Failures never produce a `ProposedAction`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposedAction {
    WouldAsk,
    KeepFollowUp,
}

impl ProposedAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WouldAsk => "would_ask",
            Self::KeepFollowUp => "keep_follow_up",
        }
    }
}

/// Failure modes isolated separately from negative (`keep_follow_up`) decisions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    MissingAnswer,
    MalformedAnswer,
    StaleSnapshot,
    Timeout,
    UnavailableModel,
    Error,
}

impl FailureKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MissingAnswer => "missing_answer",
            Self::MalformedAnswer => "malformed_answer",
            Self::StaleSnapshot => "stale_snapshot",
            Self::Timeout => "timeout",
            Self::UnavailableModel => "unavailable_model",
            Self::Error => "error",
        }
    }
}

/// Per-candidate outcome in a shadow second-opinion run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateStatus {
    Answered,
    Failed,
}

/// Review-level outcome for a complete first review under the shadow trial.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewOutcome {
    Empty,
    Completed,
    Partial,
    Failed,
    StaleSnapshot,
}

/// Subsequent owner decision recorded for a Follow-up that was evaluated by
/// the shadow trial.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnerAction {
    Session,
    Ticket,
    Here,
    Discard,
    Undo,
}

impl OwnerAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Ticket => "ticket",
            Self::Here => "here",
            Self::Discard => "discard",
            Self::Undo => "undo",
        }
    }
}

/// Validated `holds` verdict from the second opinion.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldsVerdict {
    Yes,
    No,
    Unsure,
}

/// Validated `cause` route classification from the second opinion.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CauseVerdict {
    Change,
    NewPath,
    Before,
    Unclear,
}

impl CauseVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Change => "change",
            Self::NewPath => "new_path",
            Self::Before => "before",
            Self::Unclear => "unclear",
        }
    }
}

/// Validated `intent` verdict from the second opinion.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntentVerdict {
    Stated,
    None,
    RequiredOtherwise,
}

/// Raw placement tier from the second opinion's answers alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RawTier {
    Fix,
    Ask,
    FollowUp,
    Withheld,
}

/// One parsed entry from a second-opinion checker reply (kept in memory only
/// during classification; `quote` and `source` are never persisted).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedAnswer {
    pub holds: HoldsVerdict,
    pub cause: CauseVerdict,
    pub intent: IntentVerdict,
    pub quote: String,
    pub source: String,
}

/// One eligible Follow-up's recorded shadow result (metadata only).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateRecord {
    pub finding_id: String,
    pub status: CandidateStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holds: Option<HoldsVerdict>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<CauseVerdict>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent: Option<IntentVerdict>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_tier: Option<RawTier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposed_action: Option<ProposedAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_kind: Option<FailureKind>,
    #[serde(default)]
    pub elapsed_ms: u64,
}

/// One complete first review's shadow second-opinion record (metadata only).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecondOpinionReviewRecord {
    pub schema_version: u32,
    pub review_id: String,
    pub ts_ms: u64,
    pub agent: String,
    pub model: String,
    pub effort: String,
    pub eligible_count: usize,
    pub batches_attempted: usize,
    pub batches_failed: usize,
    pub elapsed_ms: u64,
    pub status: ReviewOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_kind: Option<FailureKind>,
    #[serde(default)]
    pub candidates: Vec<CandidateRecord>,
}

/// Subsequent owner decision on a Follow-up tracked by the shadow trial.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecondOpinionOwnerDecisionRecord {
    pub schema_version: u32,
    pub review_id: String,
    pub finding_id: String,
    pub action: OwnerAction,
    pub ts_ms: u64,
}

/// A line in `change-review-second-opinion.jsonl`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SecondOpinionEvent {
    Review(SecondOpinionReviewRecord),
    OwnerDecision(SecondOpinionOwnerDecisionRecord),
}

pub(super) fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// Map a validated second-opinion answer to its raw placement tier and proposed
/// action. Matches `decide::placement`: both raw `Fix` and raw `Ask` map to
/// `ProposedAction::WouldAsk`; everything else stays `KeepFollowUp`.
pub fn classify_verdict(
    holds: HoldsVerdict,
    cause: CauseVerdict,
    intent: IntentVerdict,
    quote_found: bool,
) -> (Option<RawTier>, ProposedAction) {
    let raw_tier = match (holds, cause) {
        (HoldsVerdict::Yes, CauseVerdict::Unclear) => None,
        (HoldsVerdict::Yes, CauseVerdict::Change) if intent == IntentVerdict::Stated => {
            Some(RawTier::Ask)
        }
        (HoldsVerdict::Yes, CauseVerdict::NewPath) => Some(RawTier::Ask),
        (HoldsVerdict::Yes, CauseVerdict::Change) => Some(RawTier::Fix),
        (HoldsVerdict::Yes, CauseVerdict::Before)
            if intent == IntentVerdict::Stated && quote_found =>
        {
            Some(RawTier::Withheld)
        }
        (HoldsVerdict::Yes, CauseVerdict::Before) => Some(RawTier::FollowUp),
        (HoldsVerdict::No | HoldsVerdict::Unsure, _) => Some(RawTier::Withheld),
    };
    let proposed = match raw_tier {
        Some(RawTier::Fix | RawTier::Ask) => ProposedAction::WouldAsk,
        _ => ProposedAction::KeepFollowUp,
    };
    (raw_tier, proposed)
}

/// Classify a batch execution failure without storing raw error text.
pub fn classify_failure(message: &str) -> FailureKind {
    let lower = message.to_ascii_lowercase();
    if lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("did not finish within")
    {
        return FailureKind::Timeout;
    }
    if lower.contains("not available")
        || lower.contains("not installed")
        || lower.contains("not found on path")
        || lower.contains("could not start")
        || lower.contains("model_not_found")
        || lower.contains("unsupported_model")
    {
        return FailureKind::UnavailableModel;
    }
    if lower.contains("model")
        && [
            "not found",
            "unavailable",
            "does not exist",
            "unknown",
            "unsupported",
            "not supported",
            "no access",
            "access denied",
            "invalid",
            "deprecated",
            "retired",
            "not enabled",
        ]
        .iter()
        .any(|needle| lower.contains(needle))
    {
        return FailureKind::UnavailableModel;
    }
    FailureKind::Error
}

/// Normalize an ASCII enum label by trimming whitespace and lowercasing,
/// without stripping punctuation or Unicode symbols (so negated tokens like
/// `"¬yes"` or `"!yes"` are rejected as malformed rather than matched).
fn normalize_strict_token(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty()
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphabetic() || c == '_' || c == '-' || c.is_ascii_whitespace())
    {
        return None;
    }
    let collapsed = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    Some(collapsed.to_ascii_lowercase())
}

fn parse_strict_holds(value: &Value) -> Option<HoldsVerdict> {
    match value {
        Value::Bool(true) => Some(HoldsVerdict::Yes),
        Value::Bool(false) => Some(HoldsVerdict::No),
        Value::String(text) => match normalize_strict_token(text)?.as_str() {
            "yes" | "true" => Some(HoldsVerdict::Yes),
            "no" | "false" => Some(HoldsVerdict::No),
            "unsure" => Some(HoldsVerdict::Unsure),
            _ => None,
        },
        _ => None,
    }
}

fn parse_strict_cause(value: &Value) -> Option<CauseVerdict> {
    match value {
        Value::String(text) => match normalize_strict_token(text)?.as_str() {
            "change" => Some(CauseVerdict::Change),
            "new_path" | "new path" | "new-path" => Some(CauseVerdict::NewPath),
            "before" | "pre_existing" | "pre existing" | "pre-existing" => {
                Some(CauseVerdict::Before)
            }
            "unclear" => Some(CauseVerdict::Unclear),
            _ => None,
        },
        _ => None,
    }
}

fn parse_strict_intent(value: &Value) -> Option<IntentVerdict> {
    match value {
        Value::String(text) => match normalize_strict_token(text)?.as_str() {
            "stated" => Some(IntentVerdict::Stated),
            "none" => Some(IntentVerdict::None),
            "required_otherwise" | "required otherwise" | "required-otherwise" => {
                Some(IntentVerdict::RequiredOtherwise)
            }
            _ => None,
        },
        _ => None,
    }
}

fn optional_string(object: &serde_json::Map<String, Value>, key: &str) -> String {
    match object.get(key) {
        Some(Value::String(text)) => text.clone(),
        _ => String::new(),
    }
}

/// Extract a single top-level JSON object from `raw`, rejecting replies that
/// contain zero or multiple parseable JSON objects (e.g. concatenated
/// conflicting replies).
fn extract_single_json_object(raw: &str) -> Result<Value, FailureKind> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(FailureKind::MalformedAnswer);
    }

    // Direct single JSON object (no trailing tokens).
    if let Ok(value @ Value::Object(_)) = serde_json::from_str::<Value>(trimmed) {
        return Ok(value);
    }

    // Single fenced ```json ... ``` or ``` ... ``` block with no extra content.
    if let Some(after_open) = trimmed.strip_prefix("```")
        && let Some(first_nl) = after_open.find('\n')
        && let Some(body) = after_open[first_nl + 1..].strip_suffix("```")
        && !body.contains("```")
        && let Ok(value @ Value::Object(_)) = serde_json::from_str::<Value>(body.trim())
    {
        return Ok(value);
    }

    // Fallback for brief surrounding prose: scan all top-level `{...}` spans
    // respecting JSON strings/escapes, and accept ONLY if exactly one
    // parseable JSON object exists in the entire reply.
    let mut objects = Vec::new();
    let mut start: Option<usize> = None;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    for (idx, ch) in trimmed.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' if depth > 0 => in_string = true,
            '{' => {
                if depth == 0 {
                    start = Some(idx);
                }
                depth += 1;
            }
            '}' if depth > 0 => {
                depth -= 1;
                if depth == 0
                    && let Some(begin) = start.take()
                {
                    let slice = &trimmed[begin..=idx];
                    if let Ok(value @ Value::Object(_)) = serde_json::from_str::<Value>(slice) {
                        objects.push(value);
                        if objects.len() > 1 {
                            return Err(FailureKind::MalformedAnswer);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if objects.len() == 1 { Ok(objects.remove(0)) } else { Err(FailureKind::MalformedAnswer) }
}

/// Strictly parse a second-opinion batch reply.
///
/// Unlike the main checker's lenient parser, missing or unrecognized required
/// fields, negated tokens (such as `"¬yes"`), or concatenated JSON objects are
/// isolated as [`FailureKind::MalformedAnswer`] rather than silently defaulting
/// into a negative decision. Entries for keys outside `batch_ids` are ignored;
/// duplicate entries for the same key are marked malformed.
pub fn parse_batch_answers(
    raw: &str,
    batch_ids: &HashSet<String>,
) -> Result<HashMap<String, Result<ParsedAnswer, FailureKind>>, FailureKind> {
    let value = extract_single_json_object(raw)?;
    let items =
        value.get("findings").and_then(Value::as_array).ok_or(FailureKind::MalformedAnswer)?;

    let mut out: HashMap<String, Result<ParsedAnswer, FailureKind>> = HashMap::new();
    for item in items {
        let Some(object) = item.as_object() else {
            continue;
        };
        let Some(key) = object
            .get("key")
            .and_then(Value::as_str)
            .map(|text| text.trim().to_uppercase())
            .filter(|text| !text.is_empty())
        else {
            continue;
        };
        if !batch_ids.contains(&key) {
            continue;
        }
        match out.entry(key) {
            std::collections::hash_map::Entry::Occupied(mut existing) => {
                let _ = existing.insert(Err(FailureKind::MalformedAnswer));
            }
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(parse_entry(object));
            }
        }
    }
    Ok(out)
}

fn parse_entry(object: &serde_json::Map<String, Value>) -> Result<ParsedAnswer, FailureKind> {
    let holds =
        object.get("holds").and_then(parse_strict_holds).ok_or(FailureKind::MalformedAnswer)?;

    let cause = match object.get("cause") {
        Some(Value::Null) | None => {
            if holds == HoldsVerdict::Yes {
                return Err(FailureKind::MalformedAnswer);
            }
            CauseVerdict::Unclear
        }
        Some(Value::String(text)) if text.trim().is_empty() => {
            if holds == HoldsVerdict::Yes {
                return Err(FailureKind::MalformedAnswer);
            }
            CauseVerdict::Unclear
        }
        Some(val) => parse_strict_cause(val).ok_or(FailureKind::MalformedAnswer)?,
    };

    let intent = match object.get("intent") {
        Some(Value::Null) | None => {
            if holds == HoldsVerdict::Yes {
                return Err(FailureKind::MalformedAnswer);
            }
            IntentVerdict::None
        }
        Some(Value::String(text)) if text.trim().is_empty() => {
            if holds == HoldsVerdict::Yes {
                return Err(FailureKind::MalformedAnswer);
            }
            IntentVerdict::None
        }
        Some(val) => parse_strict_intent(val).ok_or(FailureKind::MalformedAnswer)?,
    };

    Ok(ParsedAnswer {
        holds,
        cause,
        intent,
        quote: optional_string(object, "quote"),
        source: optional_string(object, "source"),
    })
}

/// Lock file path used to serialize shadow review+reconciliation appends and
/// direct owner-decision appends without races.
fn lock_path(log_path: &Path) -> PathBuf {
    let mut lock = log_path.as_os_str().to_owned();
    lock.push(".lock");
    PathBuf::from(lock)
}

#[cfg(unix)]
struct LogLockGuard(File);

#[cfg(unix)]
impl Drop for LogLockGuard {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        unsafe {
            let _ = libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg(unix)]
fn acquire_log_lock(log_path: &Path) -> Option<LogLockGuard> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;

    let path = lock_path(log_path);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if reject_symlink_or_non_file(&path).is_err() {
        return None;
    }
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
        .ok()?;
    if !file.metadata().ok()?.file_type().is_file() {
        return None;
    }
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return None;
    }
    Some(LogLockGuard(file))
}

#[cfg(not(unix))]
struct LogLockGuard;

#[cfg(not(unix))]
fn acquire_log_lock(_log_path: &Path) -> Option<LogLockGuard> {
    Some(LogLockGuard)
}

/// Record a subsequent owner decision if the local second-opinion log already
/// tracked `(review_id, finding_id)`. Never creates the log file when the
/// trial has not tracked that finding, never stores titles, paths, or
/// references, and deduplicates consecutive identical actions (e.g. if
/// post-shadow reconciliation already recorded the same decision).
pub fn record_owner_decision_at(
    log_path: &Path,
    review_id: &str,
    finding_id: &str,
    action: OwnerAction,
) {
    let _lock = acquire_log_lock(log_path);
    if !regular_file_exists(log_path) && !regular_file_exists(&rotated_path(log_path)) {
        return;
    }
    let normalized = finding_id.trim().to_uppercase();
    let mut tracked = false;
    let mut latest_action: Option<OwnerAction> = None;
    for event in read_events(log_path) {
        match event {
            SecondOpinionEvent::Review(review) if review.review_id == review_id => {
                if review
                    .candidates
                    .iter()
                    .any(|candidate| candidate.finding_id.eq_ignore_ascii_case(&normalized))
                {
                    tracked = true;
                }
            }
            SecondOpinionEvent::OwnerDecision(dec)
                if dec.review_id == review_id
                    && dec.finding_id.eq_ignore_ascii_case(&normalized) =>
            {
                latest_action = Some(dec.action);
            }
            _ => {}
        }
    }
    if !tracked || latest_action == Some(action) {
        return;
    }
    let event = SecondOpinionEvent::OwnerDecision(SecondOpinionOwnerDecisionRecord {
        schema_version: SCHEMA_VERSION,
        review_id: review_id.to_owned(),
        finding_id: normalized,
        action,
        ts_ms: now_ms(),
    });
    let _ = append_event_to(log_path, &event);
}

/// Atomically (under the log lock) append a `Review` record and reconcile any
/// owner decisions that were already saved on disk for `review_id` while the
/// shadow check was running. Skips any candidate that already has any
/// `OwnerDecision` (including `Undo`) logged for `review_id`.
pub fn append_review_and_reconcile(
    log_path: &Path,
    record: SecondOpinionReviewRecord,
    read_saved_decisions: impl FnOnce() -> Vec<(String, OwnerAction)>,
) {
    let _lock = acquire_log_lock(log_path);
    let review_id = record.review_id.clone();
    let candidates = record.candidates.clone();
    let _ = append_event_to(log_path, &SecondOpinionEvent::Review(record));
    if candidates.is_empty() {
        return;
    }
    let saved_decisions = read_saved_decisions();
    reconcile_owner_decisions_locked(log_path, &review_id, &candidates, &saved_decisions);
}

fn reconcile_owner_decisions_locked(
    log_path: &Path,
    review_id: &str,
    candidates: &[CandidateRecord],
    saved_decisions: &[(String, OwnerAction)],
) {
    if candidates.is_empty() || saved_decisions.is_empty() {
        return;
    }
    let candidate_ids: HashSet<String> =
        candidates.iter().map(|c| c.finding_id.trim().to_uppercase()).collect();
    // Skip any finding that already has ANY OwnerDecision logged (including Undo),
    // so reconciliation can never overwrite or resurrect an undone decision.
    let mut already_logged_findings: HashSet<String> = read_events(log_path)
        .into_iter()
        .filter_map(|event| match event {
            SecondOpinionEvent::OwnerDecision(dec) if dec.review_id == review_id => {
                Some(dec.finding_id.trim().to_uppercase())
            }
            _ => None,
        })
        .collect();
    for (finding_id, action) in saved_decisions {
        let normalized = finding_id.trim().to_uppercase();
        if candidate_ids.contains(&normalized) && already_logged_findings.insert(normalized.clone())
        {
            let event = SecondOpinionEvent::OwnerDecision(SecondOpinionOwnerDecisionRecord {
                schema_version: SCHEMA_VERSION,
                review_id: review_id.to_owned(),
                finding_id: normalized,
                action: *action,
                ts_ms: now_ms(),
            });
            let _ = append_event_to(log_path, &event);
        }
    }
}

/// Rotated backup path (`change-review-second-opinion.jsonl.1`).
pub fn rotated_path(path: &Path) -> PathBuf {
    let mut rotated = path.as_os_str().to_owned();
    rotated.push(".1");
    PathBuf::from(rotated)
}

fn regular_file_exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file())
}

fn reject_symlink_or_non_file(path: &Path) -> Result<Option<u64>, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(format!(
                    "Refusing to access non-regular or symlinked metrics path: {}",
                    path.display()
                ));
            }
            Ok(Some(meta.len()))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.to_string()),
    }
}

/// Append one JSONL event to `log_path` with private `0600` permissions on Unix,
/// `O_NOFOLLOW` symlink refusal, and 10 MiB rotation.
pub fn append_event_to(log_path: &Path, event: &SecondOpinionEvent) -> Result<(), String> {
    append_event_to_with_limit(log_path, event, MAX_LOG_BYTES)
}

fn append_event_to_with_limit(
    path: &Path,
    event: &SecondOpinionEvent,
    max_bytes: u64,
) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut line = serde_json::to_string(event).map_err(|e| e.to_string())?;
    line.push('\n');

    if let Some(len) = reject_symlink_or_non_file(path)?
        && len.saturating_add(line.len() as u64) > max_bytes
    {
        let backup = rotated_path(path);
        // Never follow a symlink at the rotated path; only remove regular files or symlinks.
        if let Ok(meta) = fs::symlink_metadata(&backup)
            && !meta.file_type().is_dir()
        {
            let _ = fs::remove_file(&backup);
        }
        let _ = fs::rename(path, &backup);
    }

    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let mut file = options.open(path).map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.file_type().is_file() {
        return Err("Refusing to write to non-regular metrics file.".to_owned());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
    }
    file.write_all(line.as_bytes()).map_err(|e| e.to_string())
}

fn read_regular_file_bytes(path: &Path) -> Option<Vec<u8>> {
    if !regular_file_exists(path) {
        return None;
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let mut file: File = options.open(path).ok()?;
    if !file.metadata().ok()?.file_type().is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

/// Read all valid events from the rotated backup (if present) and active log.
/// Parses each `\n`-delimited slice independently from raw bytes so a single
/// damaged or non-UTF-8 line cannot hide valid events in the same generation.
pub fn read_events(path: &Path) -> Vec<SecondOpinionEvent> {
    let mut events = Vec::new();
    for candidate in [rotated_path(path), path.to_path_buf()] {
        let Some(bytes) = read_regular_file_bytes(&candidate) else {
            continue;
        };
        for line in bytes.split(|&b| b == b'\n') {
            let trimmed = line.trim_ascii();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(event) = serde_json::from_slice::<SecondOpinionEvent>(trimmed) {
                events.push(event);
            }
        }
    }
    events
}

/// Status of the local shadow trial log.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecondOpinionStatus {
    pub enabled: bool,
    pub model: String,
    pub effort: String,
    pub log_path: String,
    pub review_records: usize,
    pub owner_decision_records: usize,
    pub size_bytes: u64,
}

pub fn status(log_path: &Path, enabled: bool) -> SecondOpinionStatus {
    let events = read_events(log_path);
    let mut review_records = 0usize;
    let mut owner_decision_records = 0usize;
    for event in &events {
        match event {
            SecondOpinionEvent::Review(_) => review_records += 1,
            SecondOpinionEvent::OwnerDecision(_) => owner_decision_records += 1,
        }
    }
    let file_size = |p: &Path| {
        fs::symlink_metadata(p).ok().filter(|m| m.file_type().is_file()).map_or(0, |m| m.len())
    };
    let size_bytes = file_size(log_path) + file_size(&rotated_path(log_path));
    SecondOpinionStatus {
        enabled,
        model: SECOND_OPINION_MODEL.to_owned(),
        effort: SECOND_OPINION_EFFORT.to_owned(),
        log_path: log_path.to_string_lossy().into_owned(),
        review_records,
        owner_decision_records,
        size_bytes,
    }
}

/// Remove the local shadow trial log and rotated backup. Returns `true` if any
/// file was removed.
pub fn clear(log_path: &Path) -> Result<bool, String> {
    let mut removed = false;
    for candidate in [log_path.to_path_buf(), rotated_path(log_path), lock_path(log_path)] {
        match fs::remove_file(&candidate) {
            Ok(()) => removed = true,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(format!("Could not remove {}: {err}", candidate.display())),
        }
    }
    Ok(removed)
}

/// One candidate finding joined with its latest subsequent owner decision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateInspection {
    pub review_id: String,
    pub finding_id: String,
    pub model: String,
    pub effort: String,
    pub status: CandidateStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holds: Option<HoldsVerdict>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<CauseVerdict>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_tier: Option<RawTier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposed_action: Option<ProposedAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_kind: Option<FailureKind>,
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_action: Option<OwnerAction>,
}

/// Aggregated metrics from `change-review-second-opinion.jsonl`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecondOpinionSummary {
    pub schema_version: u32,
    pub reviews_total: usize,
    pub empty_reviews: usize,
    pub reviews_with_candidates: usize,
    pub reviews_completed: usize,
    pub reviews_partial: usize,
    pub reviews_failed: usize,
    pub reviews_stale_snapshot: usize,
    pub candidates_total: usize,
    pub answered_total: usize,
    pub would_ask_total: usize,
    pub would_ask_from_raw_fix: usize,
    pub would_ask_from_raw_ask: usize,
    pub keep_follow_up_total: usize,
    pub failed_candidates_total: usize,
    pub causes: BTreeMap<String, usize>,
    pub failures: BTreeMap<String, usize>,
    pub elapsed_ms_total: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms_median: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms_max: Option<u64>,
    pub owner_decisions_matched: usize,
    pub owner_decisions_by_proposal: BTreeMap<String, BTreeMap<String, usize>>,
    pub candidates: Vec<CandidateInspection>,
}

fn sorted_median(sorted: &[u64]) -> Option<u64> {
    if sorted.is_empty() {
        return None;
    }
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        Some(sorted[mid])
    } else {
        let lo = sorted[mid - 1] as u128;
        let hi = sorted[mid] as u128;
        Some(((lo + hi) / 2) as u64)
    }
}

/// Build an aggregated summary from `path` (`change-review-second-opinion.jsonl`).
pub fn summarize(path: &Path) -> SecondOpinionSummary {
    let events = read_events(path);
    let mut reviews = Vec::new();
    let mut latest_owner: HashMap<(String, String), Option<OwnerAction>> = HashMap::new();

    for event in events {
        match event {
            SecondOpinionEvent::Review(review) => reviews.push(review),
            SecondOpinionEvent::OwnerDecision(decision) => {
                let key = (decision.review_id, decision.finding_id.trim().to_uppercase());
                match decision.action {
                    OwnerAction::Undo => {
                        latest_owner.insert(key, None);
                    }
                    action => {
                        latest_owner.insert(key, Some(action));
                    }
                }
            }
        }
    }

    let mut summary = SecondOpinionSummary { schema_version: SCHEMA_VERSION, ..Default::default() };
    let mut run_elapsed: Vec<u64> = Vec::new();

    for review in reviews {
        summary.reviews_total += 1;
        if review.eligible_count > 0 {
            summary.reviews_with_candidates += 1;
        }
        match review.status {
            ReviewOutcome::Empty => summary.empty_reviews += 1,
            ReviewOutcome::Completed => summary.reviews_completed += 1,
            ReviewOutcome::Partial => summary.reviews_partial += 1,
            ReviewOutcome::Failed => summary.reviews_failed += 1,
            ReviewOutcome::StaleSnapshot => summary.reviews_stale_snapshot += 1,
        }
        if review.batches_attempted > 0 {
            summary.elapsed_ms_total = summary.elapsed_ms_total.saturating_add(review.elapsed_ms);
            run_elapsed.push(review.elapsed_ms);
        }

        for candidate in review.candidates {
            summary.candidates_total += 1;
            let key = (review.review_id.clone(), candidate.finding_id.trim().to_uppercase());
            let owner_action = latest_owner.get(&key).copied().flatten();
            match candidate.status {
                CandidateStatus::Answered => {
                    summary.answered_total += 1;
                    if let Some(cause) = candidate.cause {
                        *summary.causes.entry(cause.as_str().to_owned()).or_default() += 1;
                    }
                    match candidate.proposed_action {
                        Some(ProposedAction::WouldAsk) => {
                            summary.would_ask_total += 1;
                            match candidate.raw_tier {
                                Some(RawTier::Fix) => summary.would_ask_from_raw_fix += 1,
                                Some(RawTier::Ask) => summary.would_ask_from_raw_ask += 1,
                                _ => {}
                            }
                        }
                        Some(ProposedAction::KeepFollowUp) => {
                            summary.keep_follow_up_total += 1;
                        }
                        None => {}
                    }
                    if let (Some(proposal), Some(owner)) = (candidate.proposed_action, owner_action)
                    {
                        summary.owner_decisions_matched += 1;
                        *summary
                            .owner_decisions_by_proposal
                            .entry(proposal.as_str().to_owned())
                            .or_default()
                            .entry(owner.as_str().to_owned())
                            .or_default() += 1;
                    }
                }
                CandidateStatus::Failed => {
                    summary.failed_candidates_total += 1;
                    if let Some(kind) = candidate.failure_kind {
                        *summary.failures.entry(kind.as_str().to_owned()).or_default() += 1;
                    }
                    if let Some(owner) = owner_action {
                        summary.owner_decisions_matched += 1;
                        *summary
                            .owner_decisions_by_proposal
                            .entry("failed".to_owned())
                            .or_default()
                            .entry(owner.as_str().to_owned())
                            .or_default() += 1;
                    }
                }
            }
            summary.candidates.push(CandidateInspection {
                review_id: review.review_id.clone(),
                finding_id: candidate.finding_id,
                model: review.model.clone(),
                effort: review.effort.clone(),
                status: candidate.status,
                holds: candidate.holds,
                cause: candidate.cause,
                raw_tier: candidate.raw_tier,
                proposed_action: candidate.proposed_action,
                failure_kind: candidate.failure_kind,
                elapsed_ms: candidate.elapsed_ms,
                owner_action,
            });
        }
    }

    if !run_elapsed.is_empty() {
        run_elapsed.sort_unstable();
        summary.elapsed_ms_median = sorted_median(&run_elapsed);
        summary.elapsed_ms_max = run_elapsed.last().copied();
    }

    summary
}

/// Format a human-readable summary for `tempest review second-opinion`.
pub fn format_summary(status: &SecondOpinionStatus, summary: &SecondOpinionSummary) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Change Review second opinion (shadow trial): {}",
        if status.enabled { "enabled (opt-in)" } else { "disabled (opt-in)" }
    );
    let _ = writeln!(out, "Model: {} (effort: {})", status.model, status.effort);
    let _ = writeln!(out, "Log: {}", status.log_path);
    let _ = writeln!(
        out,
        "Complete first reviews: {} ({} with eligible findings, {} empty)",
        summary.reviews_total, summary.reviews_with_candidates, summary.empty_reviews
    );
    if summary.reviews_with_candidates > 0 {
        let _ = writeln!(
            out,
            "Review outcomes: {} completed, {} partial, {} failed, {} stale snapshot",
            summary.reviews_completed,
            summary.reviews_partial,
            summary.reviews_failed,
            summary.reviews_stale_snapshot
        );
    }
    let _ = writeln!(
        out,
        "Eligible follow-ups: {} ({} answered: {} would ask [{} from raw Ask, {} from raw Fix], {} keep follow-up; {} failed/unanswered)",
        summary.candidates_total,
        summary.answered_total,
        summary.would_ask_total,
        summary.would_ask_from_raw_ask,
        summary.would_ask_from_raw_fix,
        summary.keep_follow_up_total,
        summary.failed_candidates_total,
    );
    if !summary.causes.is_empty() {
        let parts: Vec<String> = summary.causes.iter().map(|(k, v)| format!("{k}={v}")).collect();
        let _ = writeln!(out, "Route classifications: {}", parts.join(", "));
    }
    if !summary.failures.is_empty() {
        let parts: Vec<String> = summary.failures.iter().map(|(k, v)| format!("{k}={v}")).collect();
        let _ = writeln!(out, "Failures (isolated): {}", parts.join(", "));
    }
    if let (Some(median), Some(max)) = (summary.elapsed_ms_median, summary.elapsed_ms_max) {
        let _ = writeln!(
            out,
            "Elapsed time (runs with batches): median {median} ms, max {max} ms, total {} ms",
            summary.elapsed_ms_total
        );
    }
    if summary.owner_decisions_matched > 0 {
        let _ = writeln!(
            out,
            "Subsequent owner decisions matched: {}",
            summary.owner_decisions_matched
        );
        for (proposal, actions) in &summary.owner_decisions_by_proposal {
            let parts: Vec<String> = actions.iter().map(|(k, v)| format!("{k}={v}")).collect();
            let _ = writeln!(out, "  {proposal}: {}", parts.join(", "));
        }
    }
    out.trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_verdict_caps_both_raw_fix_and_raw_ask_at_would_ask() {
        assert_eq!(
            classify_verdict(HoldsVerdict::Yes, CauseVerdict::NewPath, IntentVerdict::None, false),
            (Some(RawTier::Ask), ProposedAction::WouldAsk)
        );
        assert_eq!(
            classify_verdict(HoldsVerdict::Yes, CauseVerdict::Change, IntentVerdict::None, false),
            (Some(RawTier::Fix), ProposedAction::WouldAsk)
        );
        assert_eq!(
            classify_verdict(HoldsVerdict::Yes, CauseVerdict::Change, IntentVerdict::Stated, true),
            (Some(RawTier::Ask), ProposedAction::WouldAsk)
        );
        assert_eq!(
            classify_verdict(HoldsVerdict::Yes, CauseVerdict::Before, IntentVerdict::None, false),
            (Some(RawTier::FollowUp), ProposedAction::KeepFollowUp)
        );
        assert_eq!(
            classify_verdict(HoldsVerdict::Yes, CauseVerdict::Before, IntentVerdict::Stated, true),
            (Some(RawTier::Withheld), ProposedAction::KeepFollowUp)
        );
        assert_eq!(
            classify_verdict(HoldsVerdict::No, CauseVerdict::Unclear, IntentVerdict::None, false),
            (Some(RawTier::Withheld), ProposedAction::KeepFollowUp)
        );
        assert_eq!(
            classify_verdict(
                HoldsVerdict::Unsure,
                CauseVerdict::Unclear,
                IntentVerdict::None,
                false
            ),
            (Some(RawTier::Withheld), ProposedAction::KeepFollowUp)
        );
        assert_eq!(
            classify_verdict(HoldsVerdict::Yes, CauseVerdict::Unclear, IntentVerdict::None, false),
            (None, ProposedAction::KeepFollowUp)
        );
    }

    #[test]
    fn strict_parser_rejects_negated_tokens_concatenated_objects_and_duplicates() {
        let ids =
            HashSet::from(["F1".to_owned(), "F2".to_owned(), "F3".to_owned(), "F4".to_owned()]);
        let raw = r#"{
            "findings": [
                {"key": "f1", "holds": "yes", "cause": "new_path", "intent": "none", "why": "new route"},
                {"key": "F2", "holds": "¬yes", "cause": "new_path", "intent": "none"},
                {"key": "F3", "holds": "yes", "cause": "before", "intent": "none"},
                {"key": "F3", "holds": "yes", "cause": "new_path", "intent": "none"},
                {"key": "F99", "holds": "yes", "cause": "change", "intent": "none"}
            ]
        }"#;
        let parsed = parse_batch_answers(raw, &ids).unwrap();
        assert_eq!(parsed["F1"].as_ref().unwrap().cause, CauseVerdict::NewPath);
        assert_eq!(parsed["F2"], Err(FailureKind::MalformedAnswer));
        assert_eq!(parsed["F3"], Err(FailureKind::MalformedAnswer));
        assert!(!parsed.contains_key("F4"));
        assert!(!parsed.contains_key("F99"));

        // Concatenated conflicting JSON objects are rejected whole as malformed.
        let concat = "{\"findings\":[{\"key\":\"F1\",\"holds\":\"no\"}]}\n\
                      {\"findings\":[{\"key\":\"F1\",\"holds\":\"yes\",\"cause\":\"new_path\",\"intent\":\"none\"}]}";
        assert_eq!(parse_batch_answers(concat, &ids), Err(FailureKind::MalformedAnswer));

        // Punctuation-negated tokens like `!yes` or `?yes` are rejected as malformed.
        let bang =
            r#"{"findings":[{"key":"F1","holds":"!yes","cause":"new_path","intent":"none"}]}"#;
        assert_eq!(
            parse_batch_answers(bang, &ids).unwrap()["F1"],
            Err(FailureKind::MalformedAnswer)
        );

        // Non-JSON or missing findings array fails the whole batch as malformed.
        assert_eq!(parse_batch_answers("not json", &ids), Err(FailureKind::MalformedAnswer));
        assert_eq!(parse_batch_answers("{}", &ids), Err(FailureKind::MalformedAnswer));
    }

    #[test]
    fn median_averages_the_two_middle_values_for_even_sample_sizes() {
        assert_eq!(sorted_median(&[]), None);
        assert_eq!(sorted_median(&[100]), Some(100));
        assert_eq!(sorted_median(&[100, 900]), Some(500));
        assert_eq!(sorted_median(&[100, 300, 900]), Some(300));
        assert_eq!(sorted_median(&[100, 200, 400, 900]), Some(300));
    }

    #[test]
    fn invalid_utf8_line_does_not_hide_valid_events_in_the_same_generation() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("change-review-second-opinion.jsonl");
        let valid = SecondOpinionEvent::Review(SecondOpinionReviewRecord {
            schema_version: SCHEMA_VERSION,
            review_id: "cr-valid".to_owned(),
            ts_ms: 1_000,
            agent: SECOND_OPINION_AGENT_NAME.to_owned(),
            model: SECOND_OPINION_MODEL.to_owned(),
            effort: SECOND_OPINION_EFFORT.to_owned(),
            eligible_count: 0,
            batches_attempted: 0,
            batches_failed: 0,
            elapsed_ms: 0,
            status: ReviewOutcome::Empty,
            failure_kind: None,
            candidates: Vec::new(),
        });
        append_event_to(&log_path, &valid).unwrap();
        let mut raw = fs::read(&log_path).unwrap();
        raw.extend_from_slice(b"{\"corrupt\":\xff}\n");
        fs::write(&log_path, raw).unwrap();

        let events = read_events(&log_path);
        assert_eq!(events, vec![valid]);
        let st = status(&log_path, true);
        assert_eq!(st.review_records, 1);
        let summary = summarize(&log_path);
        assert_eq!(summary.reviews_total, 1);
        assert_eq!(summary.empty_reviews, 1);
    }

    #[cfg(unix)]
    #[test]
    fn metrics_writer_and_reader_refuse_symlinks() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("unrelated.txt");
        fs::write(&target, "keep intact\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();

        let log_path = dir.path().join("change-review-second-opinion.jsonl");
        symlink(&target, &log_path).unwrap();

        let event = SecondOpinionEvent::Review(SecondOpinionReviewRecord {
            schema_version: SCHEMA_VERSION,
            review_id: "cr-sym".to_owned(),
            ts_ms: 1_000,
            agent: SECOND_OPINION_AGENT_NAME.to_owned(),
            model: SECOND_OPINION_MODEL.to_owned(),
            effort: SECOND_OPINION_EFFORT.to_owned(),
            eligible_count: 0,
            batches_attempted: 0,
            batches_failed: 0,
            elapsed_ms: 0,
            status: ReviewOutcome::Empty,
            failure_kind: None,
            candidates: Vec::new(),
        });
        assert!(append_event_to(&log_path, &event).is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), "keep intact\n");
        assert_eq!(fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o644);
        assert!(read_events(&log_path).is_empty());
        assert_eq!(status(&log_path, true).size_bytes, 0);
    }

    #[test]
    fn failure_classifier_separates_timeouts_unavailable_models_and_errors() {
        assert_eq!(
            classify_failure("Codex did not finish within 15 minutes."),
            FailureKind::Timeout
        );
        assert_eq!(classify_failure("request timed out"), FailureKind::Timeout);
        assert_eq!(
            classify_failure("Codex is not available: not found on PATH"),
            FailureKind::UnavailableModel
        );
        assert_eq!(
            classify_failure("Codex exited with code 1: error: model `gpt-6.1-terra` not found"),
            FailureKind::UnavailableModel
        );
        assert_eq!(
            classify_failure("Codex exited with code 1: internal server error"),
            FailureKind::Error
        );
    }

    #[test]
    fn reconciliation_never_restores_undone_decision_or_double_counts_direct_log() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("change-review-second-opinion.jsonl");
        let candidate = CandidateRecord {
            finding_id: "F1".to_owned(),
            status: CandidateStatus::Answered,
            holds: Some(HoldsVerdict::Yes),
            cause: Some(CauseVerdict::NewPath),
            intent: Some(IntentVerdict::None),
            raw_tier: Some(RawTier::Ask),
            proposed_action: Some(ProposedAction::WouldAsk),
            failure_kind: None,
            elapsed_ms: 100,
        };
        let review = SecondOpinionReviewRecord {
            schema_version: SCHEMA_VERSION,
            review_id: "cr-race".to_owned(),
            ts_ms: 1_000,
            agent: SECOND_OPINION_AGENT_NAME.to_owned(),
            model: SECOND_OPINION_MODEL.to_owned(),
            effort: SECOND_OPINION_EFFORT.to_owned(),
            eligible_count: 1,
            batches_attempted: 1,
            batches_failed: 0,
            elapsed_ms: 100,
            status: ReviewOutcome::Completed,
            failure_kind: None,
            candidates: vec![candidate.clone()],
        };

        // 1. Reconcile logs `Here`; a subsequent direct log of the same `Here` action is not
        //    double-counted in status.
        append_review_and_reconcile(&log_path, review, || {
            vec![("F1".to_owned(), OwnerAction::Here)]
        });
        record_owner_decision_at(&log_path, "cr-race", "F1", OwnerAction::Here);
        assert_eq!(status(&log_path, true).owner_decision_records, 1);

        // 2. Owner undoes `F1`; a stale reconciliation carrying `Ticket` must NOT restore `Ticket`.
        record_owner_decision_at(&log_path, "cr-race", "F1", OwnerAction::Undo);
        reconcile_owner_decisions_locked(
            &log_path,
            "cr-race",
            &[candidate],
            &[("F1".to_owned(), OwnerAction::Ticket)],
        );
        let summary = summarize(&log_path);
        assert_eq!(summary.owner_decisions_matched, 0);
        assert_eq!(summary.candidates[0].owner_action, None);
    }
}
