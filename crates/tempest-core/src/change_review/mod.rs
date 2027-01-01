//! Change review: a review of a worktree's change before a pull request
//! is opened, for the agent (or person) who wrote it.
//!
//! Two reviewers, each a fresh read-only agent run that has not seen the
//! author's conversation, look for defects on their own ([`prompt`]).
//! They report facts, not severities. What happens next is code
//! ([`decide`]): each finding is checked against the diff and rated by a
//! fixed table, and what is minor, pre-existing or not tied to the change
//! is withheld and counted, not shown. A third run then checks what is
//! left against the code: does it hold, did this change cause it, and
//! does anything written say the behaviour is meant. The report is made
//! to be handed to an agent unread: **fix** holds what passed, **ask**
//! what would undo something written down as intended. A review that
//! finds nothing says so, and that is an ordinary result.
//!
//! Everything here blocks (agent runs take minutes) and touches disk;
//! callers run it off the main thread. No GPUI.

mod architecture;
pub mod decide;
pub mod eval;
pub mod eval_capture;
pub mod eval_repairs;
pub mod follow_ups;
pub mod local_omlx;
pub mod page;
pub mod progress;
pub mod prompt;
pub mod replay;
mod rereview;
pub mod scope;
pub mod second_opinion;
pub mod settings;
pub mod snapshot;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::config::{ChangeReviewBackend, Paths, home_dir, write_atomic_private_under};
use crate::pr::understanding::{
    AgentContext, AgentInvocation, CommandRunner, RedactKeys, ReviewAgentKind, extract_json_object,
    lenient_enum, lenient_usize, loose_key, strip_nulls,
};
pub use crate::review_stats::ReviewSource;
use crate::review_stats::{
    self, ChangeReviewCompletedEvent, ChangeReviewerStat, FocusedPassStat, ReviewTelemetryEvent,
};
pub use decide::standalone_harm_why;
pub use eval_capture::{CapturedPair, CapturedPairSide, EvalCaptureConfig, EvalPairCapture};
pub use page::{asked_about, round_text};
pub use replay::{HarmInputRecord, HarmStageRecord};

/// Run a single headless checker/drafting prompt with Change Review's pinned
/// check-stage model and effort.
pub fn run_check_prompt(
    context: &AgentContext<'_>,
    agent: ReviewAgentKind,
    cwd: &Path,
    prompt: &str,
    timeout: Duration,
) -> Result<String, String> {
    settings::run(context, agent, settings::Stage::Check, cwd, prompt, timeout)
}
use decide::{Assessed, Sources, assess, pair_by_text};
use scope::ChangeScope;

pub const REPORT_SCHEMA_VERSION: u32 = 2;
/// Error message returned when a review is cancelled mid-flight.
pub const CANCELLED_ERROR: &str = "Review cancelled.";
/// MCP prompt name (exposed as `/tempest:change-review` in clients that mount
/// MCP prompts as `/server:prompt`).
pub const PROMPT_NAME: &str = "change-review";
/// Slash command name exposed across agents (`/tempest:change-review`).
pub const COMMAND_NAME: &str = "tempest:change-review";
/// Short description shown in agent slash-command pickers and `prompts/list`.
pub const COMMAND_DESCRIPTION: &str = "Run Tempest Change Review on the current worktree";
/// How to run a review and what to do with its report, whenever one is run.
pub const AGENT_HOW: &str = "How: stage new files first (git add), since untracked files are not reviewed. Call start_change_review with `request` set to what the user asked for, in their own words: the change is measured against it. It returns at once with a review_id, and the review takes several minutes. Call wait_for_change_review with that id, and again each time it answers that the review is still running. When it is done: fix every finding under Fix, and only what the finding describes: do not widen the change to code around it. A finding marked not checked was not verified: check it against the code first, and leave it alone if it is wrong, was there before this change, or is done on purpose. Change nothing for a finding under Ask first: something written (it is quoted) says the behaviour is meant, or the finding is a defect only under one reading of the request, or the code that is wrong is older than this change and fixing it would widen the change, or the rules had withheld it as not this change's and the check says it is, so tell the user the finding and the quotation and let them decide. Follow-ups are real problems this change did not cause: do not look into them or fix any of your own accord, and do not hold up a pull request for them. Once the rest is dealt with, list them to the user in one message, those marked serious first, and ask what to do with each: a new session, a ticket, a fix here in a commit of its own, or nothing. Then call handle_follow_up (or run `tempest review follow-up`) for each with what they chose. If they do not choose, leave it. Leave alone what the report counts as not shown: it is minor, was there before the change, is not part of it or could not be confirmed, and it is no reason to change anything. A report with nothing in it means the change is ready, and is not a reason to look for something to fix. Review one change at most twice (once, and once more after fixing what it found), then tell the user what is left. The second time is a re-review, and is started the same way: it looks for new findings only in what you edited since the first, and says of each earlier finding whether it is resolved or still present. A finding it counts as resolved needs nothing further. One still present is to be fixed as before when it is under Fix, and stays the user's to decide when it is under Ask first. One carried forward because its file was not edited, or because the check could not tell: if you have already dealt with it, tell the user so and change nothing more for it. Do not ask for a review of the whole change again (`full`, or `tempest review --full`) unless the user does: it raises new small findings all over the change, and fixing those is how a change grows.";

/// Maximum characters forwarded from a `/tempest:change-review` argument,
/// matching the reviewer prompt cap in [`prompt`].
pub const MAX_COMMAND_REQUEST_CHARS: usize = prompt::MAX_REQUEST_CHARS;

/// Prompt text delivered to an agent when the user invokes
/// `/tempest:change-review` (via MCP `prompts/get` or an agent skill).
pub fn mcp_command_prompt(extra_request: Option<&str>) -> String {
    let extra = extra_request.map(str::trim).filter(|text| !text.is_empty());
    match extra {
        Some(note) => {
            let note: String = note.chars().take(MAX_COMMAND_REQUEST_CHARS).collect();
            format!(
                "Run Tempest Change Review on the current worktree now using the Tempest MCP tools (`start_change_review` and `wait_for_change_review`).\n\nAdditional context from the user's command invocation (combine with what the user asked for earlier in this conversation when passing `request`, or use as `request` if this is the first message):\n{note}\n\n{AGENT_HOW}"
            )
        }
        None => format!(
            "Run Tempest Change Review on the current worktree now using the Tempest MCP tools (`start_change_review` and `wait_for_change_review`).\n\n{AGENT_HOW}"
        ),
    }
}

/// How long one reviewer may take.
pub const REVIEW_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// How long pairing the two reviewers' findings may take.
const PAIRING_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// More findings than this from one reviewer are not paired by a model.
const MAX_PAIRED: usize = 60;
/// How long checking one batch of findings may take.
const CHECK_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// How many findings one checker run is given, and how many are checked
/// at all: the batches run at once.
const CHECK_BATCH: usize = 8;
const MAX_CHECKED: usize = 5 * CHECK_BATCH;
/// How many findings the rules withheld as not the change's are checked,
/// to be offered as follow-ups.
const MAX_FOLLOW_UPS_CHECKED: usize = CHECK_BATCH;

lenient_enum! {
    /// What a defect costs. The classes of the review rubric.
    pub enum Consequence {
        DataLoss => "data_loss" | "data_corruption",
        SecretLeak => "secret_leak" | "privacy_leak",
        BoundaryBreak => "boundary_break" | "security_boundary",
        Outage => "outage",
        Crash => "crash" | "hang",
        WrongResult => "wrong_result",
        SilentFailure => "silent_failure",
        LostWork => "lost_work" | "repeated_work",
        BypassableCheck => "bypassable_check",
        CompatBreak => "compat_break" | "compatibility_break",
        UnmetRequirement => "unmet_requirement",
        RuleViolation => "rule_violation",
        TestGap => "test_gap" | "test_only",
        Nuisance => "nuisance" | "cosmetic",
        Style => "style" | "nit",
        Unclear => "unclear",
    }
    default Unclear
}

lenient_enum! {
    /// What it takes for the defect to happen.
    pub enum Trigger {
        NormalUse => "normal_use" | "normal" | "realistic",
        Unusual => "unusual" | "contrived",
        OperatorAction => "operator_action" | "manual",
        Unclear => "unclear",
    }
    default Unclear
}

lenient_enum! {
    /// Where the defect comes from, by the reviewer's account.
    pub enum Origin {
        Introduced => "introduced",
        NewlyExposed => "newly_exposed" | "exposed",
        Requested => "requested",
        PreExisting => "pre_existing" | "preexisting",
        Unclear => "unclear",
    }
    default Unclear
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Nit,
    Minor,
    Major,
    Blocker,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nit => "nit",
            Self::Minor => "minor",
            Self::Major => "major",
            Self::Blocker => "blocker",
        }
    }
}

/// Where a finding stands in the report, most pressing first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    /// To be fixed: it holds, this change caused it, and nothing written
    /// says the behaviour is meant. (Reports from before the check called
    /// these "must fix" and "worth a look".)
    #[serde(alias = "must_fix", alias = "worth_a_look")]
    Fix,
    /// It holds and this change caused it, but something written says
    /// the behaviour is meant: the author decides.
    Ask,
    /// It holds, and the change did not cause it: for the user to hand to
    /// another session, file, fix or drop. It does not hold up the change.
    FollowUp,
    /// Kept, and not shown unless asked for.
    Withheld,
}

lenient_enum! {
    /// Whether the code does what a finding says, by the checker's reading.
    pub enum Holds {
        Yes => "yes" | "true",
        No => "no" | "false",
        Unsure => "unsure",
    }
    default Unsure
}

lenient_enum! {
    /// Whether the change brought the problem, by the checker's reading.
    /// `new_path`: the code that is wrong is older, and the change adds a
    /// new way to reach it.
    pub enum Cause {
        Change => "change",
        NewPath => "new_path" | "new path",
        Before => "before" | "pre_existing",
        Unclear => "unclear",
    }
    default Unclear
}

lenient_enum! {
    /// In a re-review, whether the problem came with the edit since the
    /// last review, or the code as it was reviewed had it already.
    pub enum Since {
        Edit => "edit" | "caused",
        ThereBefore => "there_before" | "there before" | "before",
        Unasked => "unasked",
    }
    default Unasked
}

lenient_enum! {
    /// What is written down about the behaviour a finding objects to:
    /// that it is meant (`stated`), nothing, or that it should be as the
    /// finding wants.
    pub enum Intent {
        Stated => "stated",
        None => "none",
        RequiredOtherwise => "required_otherwise",
    }
    default None
}

lenient_enum! {
    /// Whether a finding is a defect however the request is read (`one`),
    /// or only under one of the readings the request's words allow (`open`).
    pub enum Reading {
        One => "one",
        Open => "open",
    }
    default One
}

lenient_enum! {
    /// How bad the worst realistic outcome is if a finding under Ask first
    /// is left as it is. Orders that list; moves nothing.
    pub enum Harm {
        Serious => "serious",
        Limited => "limited",
        Unrated => "unrated",
    }
    default Unrated
}

lenient_enum! {
    /// How an earlier review's finding stands now that the change has been
    /// edited. `unchanged` is never the checker's answer: it is what a
    /// finding is when the edit did not touch its file, and nobody was asked.
    pub enum Standing {
        Resolved => "resolved" | "fixed",
        StillPresent => "still_present" | "present" | "still_open",
        CannotTell => "cannot_tell" | "unsure" | "unclear",
        Unchanged => "unchanged",
    }
    default CannotTell
}

/// A finding an earlier review made, carried into a re-review as something
/// still owed an answer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Carried {
    /// The review it is carried from, and its id there.
    pub review: String,
    pub id: String,
    /// How many reviews in a row have carried it.
    pub rounds: u32,
    pub standing: Standing,
    /// What the checker traced, when it was asked.
    #[serde(deserialize_with = "lenient_text")]
    pub why: String,
    /// For `resolved`: the code that now prevents it, and where.
    #[serde(deserialize_with = "lenient_text")]
    pub quote: String,
    #[serde(deserialize_with = "lenient_text")]
    pub source: String,
}

/// What kind of review a report is of, and for a re-review what the round
/// did: how much the fix changed, and what became of the earlier findings.
/// Round over round, this is how much fixing grows a change.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Round {
    /// 1 for a review of the whole change, one more for each re-review after it.
    pub number: u32,
    /// Why the whole change was reviewed. `None` for a re-review.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_because: Option<String>,
    /// The review this one follows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous: Option<String>,
    /// What was edited since that review.
    pub fix_files: usize,
    pub fix_additions: usize,
    pub fix_deletions: usize,
    /// Of that review's findings under Fix and Ask first.
    pub resolved: usize,
    pub still_open: usize,
    /// Findings under Fix and Ask first that this review made itself.
    pub new_findings: usize,
}

impl Round {
    pub fn is_rereview(&self) -> bool {
        self.full_because.is_none()
    }
}

/// Whether `source` labels the review request rather than a file path whose
/// name happens to begin with `request` (such as `request-policy.md:1`).
/// Bare `request` and request-prefixed labels (`request (paragraph 2)`,
/// `request: ...`, `request, ...`) are reserved for the owner's review request
/// without falling back to a repository file on miss; cite a root file named
/// `request` explicitly with a relative path such as `./request:12`.
pub(super) fn is_request_source(source: &str) -> bool {
    let lower = source.trim().trim_matches('`').trim().to_ascii_lowercase();
    lower == "request"
        || lower.strip_prefix("request").is_some_and(|rest| {
            rest.starts_with(|c: char| c.is_whitespace() || matches!(c, '(' | ':' | ','))
        })
}

/// Informational provenance for a checker's intent quotation or
/// alternative-reading passage. Never alters tier placement, Fix eligibility,
/// or verification semantics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CitationProvenance {
    /// Found in the request passed to the review.
    Request,
    /// Found in the base revision (at the cited path, its pre-rename path, or
    /// lines removed in the diff) and still present in the reviewed version.
    Base,
    /// Found in the base revision (or removed diff lines) and no longer present
    /// in the reviewed version at the cited path.
    BaseRemoved,
    /// Found only in the reviewed version at the cited path (not at that path
    /// in base; may be new, moved, or reworded — not an authorship claim).
    ReviewedOnly,
    /// Matched only across combined diff rows (for example a removed line and
    /// its replacement), not found intact in base or the reviewed file alone.
    DiffSpan,
    /// Found in the reviewed worktree or diff, but the base revision (or the
    /// full reviewed file) could not be compared.
    BaseUnavailable,
    /// The cited source could not be inspected inside this worktree (external
    /// path, missing or unreadable file, or missing request).
    Unavailable,
    /// The cited source was inspected inside this worktree (or the request),
    /// and the quotation was not found there.
    Unverified,
}

/// What the checker made of a finding.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Check {
    pub holds: Holds,
    pub cause: Cause,
    pub intent: Intent,
    /// What is written, in its own words, when `intent` is not `none`.
    #[serde(deserialize_with = "lenient_text")]
    pub quote: String,
    /// Where: `path:line`, or `request`.
    #[serde(deserialize_with = "lenient_text")]
    pub source: String,
    /// The quotation is where the checker says it is.
    pub quote_found: bool,
    /// Informational provenance of the intent quotation, when checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote_provenance: Option<CitationProvenance>,
    #[serde(deserialize_with = "lenient_text")]
    pub why: String,
    /// Asked only of what would otherwise be fixed.
    pub reading: Reading,
    /// When the reading is open: the passage that can be read two ways,
    /// where it is, whether it was found there, and the reading under
    /// which the code is right.
    #[serde(deserialize_with = "lenient_text")]
    pub passage: String,
    #[serde(deserialize_with = "lenient_text")]
    pub passage_source: String,
    pub passage_found: bool,
    /// Informational provenance of the alternative-reading passage, when checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passage_provenance: Option<CitationProvenance>,
    #[serde(deserialize_with = "lenient_text")]
    pub other_reading: String,
    /// Asked only in a re-review. When the problem was there before the
    /// edit: the code as it was reviewed that shows it, where it is, and
    /// whether it was found there in the state that was reviewed.
    #[serde(alias = "since_review")]
    pub since_review: Since,
    #[serde(alias = "reviewed_quote", deserialize_with = "lenient_text")]
    pub reviewed_quote: String,
    #[serde(alias = "reviewed_source", deserialize_with = "lenient_text")]
    pub reviewed_source: String,
    pub reviewed_found: bool,
    /// Asked only of what is headed for Ask first, with the reason.
    pub harm: Harm,
    #[serde(deserialize_with = "lenient_text")]
    pub harm_why: String,
}

/// Migrate any legacy plaintext `changeReviewLocalOmlx.apiKey` into the
/// persistent secret store and scrub it from `config.json` using a single-pass
/// two-phase compare-and-swap (CAS) so:
/// - Keychain I/O never runs while holding `config.json.lock` (F10),
/// - a concurrently replaced key on disk is never erased unmigrated, and any
///   freshly written stale Keychain entry is rolled back on CAS conflict (F1/F7),
/// - a damaged file is never overwritten (F6),
/// - a freshly rejected/invalidated endpoint observed on CAS miss is respected
///   rather than overridden by the older snapshot (F4), and
/// - client construction pairs the migrated key with its matching endpoint
///   snapshot across the entire review (F5/F10/F12).
fn maybe_migrate_and_scrub_legacy_omlx_api_key(
    context: &AgentContext<'_>,
    paths: &Paths,
) -> (Option<String>, Option<crate::config::AppConfig>) {
    if context.config.legacy_change_review_local_omlx_api_key.is_some()
        && paths.config_file().is_file()
    {
        // Phase 1 (unlocked): strictly read current disk config outside
        // `config.json.lock` so a pending Keychain prompt never blocks other
        // config writers (F10), while distinguishing malformed/unreadable JSON
        // from a valid config already scrubbed by another process (F3).
        let Ok(snapshot) = crate::config::AppConfig::try_load_from(&paths.config_file()) else {
            // `config.json` became unreadable or malformed: return `None` so
            // `local_omlx_client_from_config_with_key` keeps the in-memory
            // custom endpoint instead of redirecting to default port 8989.
            return (context.resolve_and_migrate_omlx_api_key(None).key, None);
        };
        let Some(candidate_key) = snapshot.legacy_change_review_local_omlx_api_key.clone() else {
            // Disk holds a well-formed config whose legacy key was already
            // migrated & scrubbed by another process. Forward `Some(snapshot)`
            // so preflight pairs the current Keychain key with disk's endpoint
            // rather than a stale in-memory endpoint (F3), skipping Keychain
            // lookup if the disk endpoint is already rejected.
            if snapshot.change_review_local_omlx_endpoint_invalid() {
                return (None, Some(snapshot));
            }
            return (context.resolve_and_migrate_omlx_api_key(None).key, Some(snapshot));
        };
        let migration = context.resolve_and_migrate_omlx_api_key(Some(candidate_key.as_str()));
        if !migration.safe_to_scrub {
            return (migration.key, Some(snapshot));
        }
        // Phase 2 (brief lock, zero Keychain I/O): CAS-clear `apiKey` only if
        // the file on disk still holds the exact `candidate_key` we just
        // verified in Keychain. On CAS conflict with a replacement key, roll
        // back our stale Keychain write so the replacement key survives (F7).
        let cas = crate::config::AppConfig::update_locked(paths, |fresh| {
            if fresh.legacy_change_review_local_omlx_api_key.as_deref()
                == Some(candidate_key.as_str())
            {
                fresh.clear_legacy_change_review_local_omlx_api_key();
                Ok::<_, std::io::Error>((true, true))
            } else {
                Ok::<_, std::io::Error>((false, false))
            }
        });
        return match cas {
            Ok((updated_cfg, true)) => (migration.key, Some(updated_cfg)),
            Ok((fresh_cfg, false)) => {
                if migration.wrote_new_entry
                    && fresh_cfg.legacy_change_review_local_omlx_api_key.is_some()
                {
                    context.rollback_omlx_api_key(&candidate_key);
                }
                // Respect a freshly invalidated endpoint written while waiting
                // on Keychain (F4); otherwise keep the snapshot that matches
                // `migration.key` so a new endpoint isn't paired with an old key.
                if fresh_cfg.change_review_local_omlx_endpoint_invalid() {
                    (migration.key, Some(fresh_cfg))
                } else {
                    (migration.key, Some(snapshot))
                }
            }
            Err(_) => (migration.key, Some(snapshot)),
        };
    }
    (
        context
            .resolve_and_migrate_omlx_api_key(
                context.config.legacy_change_review_local_omlx_api_key.as_deref(),
            )
            .key,
        None,
    )
}

/// Config snapshot and resolved key captured together at review entry so
/// preflight pairs the entry-frozen endpoint with its matching credential
/// instead of re-reading a later rotated Keychain entry (F5/F8/F10/F12).
struct EntryOmlxSnapshot {
    key: Option<String>,
    config: crate::config::AppConfig,
}

/// Build a loopback oMLX client from Tempest config and Keychain/env/oMLX
/// config, refusing to silently fall back to default port 8989 when
/// `config.json` specified an invalid endpoint. Migrates any legacy plaintext
/// `changeReviewLocalOmlx.apiKey` into Keychain and scrubs `config.json` (F9),
/// preserves any endpoint/model snapshot and key already resolved at review
/// entry (F5/F8/F10/F12), and uses a shared per-user lock directory across
/// Tempest profiles (F14) plus a secondary profile-local lock directory for
/// upgrade compatibility (F13).
#[cfg(test)]
fn local_omlx_client_from_config(
    context: &AgentContext<'_>,
    paths: &Paths,
    migrated_entry_cfg: Option<&crate::config::AppConfig>,
) -> Result<local_omlx::LocalOmlxClient, String> {
    let entry = migrated_entry_cfg.map(|cfg| EntryOmlxSnapshot { key: None, config: cfg.clone() });
    local_omlx_client_from_config_with_key(context, paths, entry.as_ref())
        .map(|(client, _)| client)
        .map_err(|(err, _, _)| err)
}

type LocalClientBuildErr = (String, Option<String>, Option<String>);

fn local_omlx_client_from_config_with_key(
    context: &AgentContext<'_>,
    paths: &Paths,
    migrated_entry: Option<&EntryOmlxSnapshot>,
) -> Result<(local_omlx::LocalOmlxClient, Option<String>), LocalClientBuildErr> {
    let config = migrated_entry.map_or(context.config, |e| &e.config);
    if config.change_review_local_omlx_endpoint_invalid() {
        return Err((
            "configured local oMLX endpoint is invalid (must be a loopback http:// URL with no path or credentials); refusing to contact default port 8989"
                .to_owned(),
            migrated_entry.and_then(|e| e.key.clone()),
            config.legacy_change_review_local_omlx_api_key.clone(),
        ));
    }
    let (keychain_key, fresh_cfg) = if let Some(entry) = migrated_entry
        && entry.config.legacy_change_review_local_omlx_api_key.is_none()
    {
        // Entry migration already migrated & scrubbed the key and captured the
        // matching endpoint/model snapshot; reuse the entry-resolved key rather
        // than re-reading Keychain (F5/F8/F10/F12).
        (entry.key.clone(), None)
    } else {
        maybe_migrate_and_scrub_legacy_omlx_api_key(context, paths)
    };
    // Pair the migrated key with the matching endpoint/model from the same
    // config snapshot so a replacement credential is never sent to an older
    // snapshot endpoint (F1/F3/F10/F12).
    let effective = fresh_cfg.as_ref().unwrap_or(config);
    let extra_legacy_key = effective.legacy_change_review_local_omlx_api_key.clone();
    if effective.change_review_local_omlx_endpoint_invalid() {
        return Err((
            "configured local oMLX endpoint is invalid (must be a loopback http:// URL with no path or credentials); refusing to contact default port 8989"
                .to_owned(),
            keychain_key,
            extra_legacy_key,
        ));
    }
    let endpoint = effective.change_review_local_omlx_endpoint();
    let model = effective.change_review_local_omlx_model();
    let api_key = local_omlx::resolve_api_key(
        keychain_key.as_deref(),
        std::env::var("OMLX_API_KEY").ok().as_deref(),
        &home_dir(),
    );
    let shared_lock_dir = home_dir().join(".cache/tempest/omlx-locks");
    let client = local_omlx::LocalOmlxClient::new(&endpoint, model, api_key.clone())
        .map_err(|err| (err, api_key, extra_legacy_key.clone()))?;
    Ok((
        client.with_lock_dir(shared_lock_dir).with_legacy_lock_dir(paths.root().join("locks")),
        extra_legacy_key,
    ))
}

struct LocalOmlxPreflightError {
    model: String,
    endpoint: String,
    reason: String,
}

fn preflight_local_omlx(
    context: &AgentContext<'_>,
    paths: &Paths,
    migrated_entry: Option<&EntryOmlxSnapshot>,
) -> Result<local_omlx::LocalOmlxClient, LocalOmlxPreflightError> {
    let effective = migrated_entry.map_or(context.config, |e| &e.config);
    // Collect non-Keychain secret sources (trimmed OMLX_API_KEY env, ~/.omlx
    // settings file, and un-scrubbed legacy config keys) without triggering a
    // Keychain lookup on rejected endpoints. All secrets are registered on the
    // client BEFORE preflight runs so overlapping keys are redacted in a single
    // merged pass BEFORE any 120/240-char diagnostic truncation (F1/F3/F4/F5/F10).
    let mut base_extra_keys: Vec<String> = Vec::new();
    if let Ok(env_val) = std::env::var("OMLX_API_KEY") {
        let trimmed = env_val.trim();
        if !trimmed.is_empty() {
            base_extra_keys.push(trimmed.to_owned());
        }
    }
    if let Some(file_key) = local_omlx::resolve_api_key(None, None, &home_dir()) {
        base_extra_keys.push(file_key);
    }
    if let Some(legacy_key) = effective.legacy_change_review_local_omlx_api_key.as_deref() {
        base_extra_keys.push(legacy_key.to_owned());
    }
    if let Some(ctx_legacy_key) = context.config.legacy_change_review_local_omlx_api_key.as_deref()
    {
        base_extra_keys.push(ctx_legacy_key.to_owned());
    }
    if let Some(entry_key) = migrated_entry.and_then(|e| e.key.as_deref()) {
        base_extra_keys.push(entry_key.to_owned());
    }

    match local_omlx_client_from_config_with_key(context, paths, migrated_entry) {
        Ok((client, extra_legacy_key)) => {
            if let Some(key) = extra_legacy_key {
                base_extra_keys.push(key);
            }
            let client = client.with_extra_redaction_keys(base_extra_keys);
            match client.preflight() {
                Ok(()) => Ok(client),
                Err(reason) => Err(LocalOmlxPreflightError {
                    model: client.redact(client.model()),
                    endpoint: client.redact(client.endpoint()),
                    reason: client.redact(&reason),
                }),
            }
        }
        Err((reason, already_resolved_key, extra_legacy_key)) => {
            if let Some(key) = already_resolved_key {
                base_extra_keys.push(key);
            }
            if let Some(key) = extra_legacy_key {
                base_extra_keys.push(key);
            }
            let secret_refs: Vec<&str> = base_extra_keys.iter().map(String::as_str).collect();
            let redact_all = |text: &str| local_omlx::redact_secrets_from_text(text, &secret_refs);
            Err(LocalOmlxPreflightError {
                model: redact_all(&effective.change_review_local_omlx_model()),
                endpoint: redact_all(&effective.change_review_local_omlx_endpoint()),
                reason: redact_all(&reason),
            })
        }
    }
}

fn standing_from_local_answer(ans: local_omlx::LocalStandingAnswer) -> rereview::StandingAnswer {
    rereview::StandingAnswer {
        key: ans.key,
        standing: match ans.standing.as_str() {
            "resolved" => Standing::Resolved,
            "still_present" => Standing::StillPresent,
            _ => Standing::CannotTell,
        },
        quote: ans.quote,
        source: normalize_local_source_citation(&ans.source),
        why: ans.why,
    }
}

/// Strip `base/`, `head/`, or `reviewed/` prefixes that local snapshot tools
/// print in their output headers so downstream citation verifiers look up real
/// repository paths (while leaving `request` labels untouched).
fn normalize_local_source_citation(raw: &str) -> String {
    let trimmed = raw.trim();
    if is_request_source(trimmed) {
        return trimmed.to_owned();
    }
    let stripped = trimmed
        .strip_prefix("reviewed/")
        .or_else(|| trimmed.strip_prefix("head/"))
        .or_else(|| trimmed.strip_prefix("base/"))
        .unwrap_or(trimmed);
    stripped.to_owned()
}

fn check_from_local_answer(ans: local_omlx::LocalCheckAnswer) -> Check {
    Check {
        holds: match ans.holds.as_str() {
            "yes" => Holds::Yes,
            "no" => Holds::No,
            _ => Holds::Unsure,
        },
        cause: match ans.cause.as_str() {
            "change" => Cause::Change,
            "new_path" => Cause::NewPath,
            "before" => Cause::Before,
            _ => Cause::Unclear,
        },
        intent: match ans.intent.as_str() {
            "stated" => Intent::Stated,
            "required_otherwise" => Intent::RequiredOtherwise,
            _ => Intent::None,
        },
        quote: ans.quote,
        source: normalize_local_source_citation(&ans.source),
        why: ans.why,
        since_review: match ans.since_review.as_deref() {
            Some("edit") => Since::Edit,
            Some("there_before") => Since::ThereBefore,
            _ => Since::Unasked,
        },
        reviewed_quote: ans.reviewed_quote,
        reviewed_source: normalize_local_source_citation(&ans.reviewed_source),
        ..Default::default()
    }
}

/// How bad one finding is if left, as the checker answers it.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct HarmAnswer {
    #[serde(deserialize_with = "lenient_text")]
    key: String,
    harm: Harm,
    #[serde(deserialize_with = "lenient_text")]
    because: String,
}

impl RedactKeys for Check {
    fn redact_keys(&mut self, redact: &dyn Fn(&str) -> String) {
        self.quote = redact(&self.quote);
        self.source = redact(&self.source);
        self.why = redact(&self.why);
        self.passage = redact(&self.passage);
        self.passage_source = redact(&self.passage_source);
        self.other_reading = redact(&self.other_reading);
        self.reviewed_quote = redact(&self.reviewed_quote);
        self.reviewed_source = redact(&self.reviewed_source);
        self.harm_why = redact(&self.harm_why);
    }
}

impl RedactKeys for HashMap<String, Check> {
    fn redact_keys(&mut self, redact: &dyn Fn(&str) -> String) {
        for check in self.values_mut() {
            check.redact_keys(redact);
        }
    }
}

impl RedactKeys for HarmAnswer {
    fn redact_keys(&mut self, redact: &dyn Fn(&str) -> String) {
        self.because = redact(&self.because);
    }
}

impl RedactKeys for Vec<HarmAnswer> {
    fn redact_keys(&mut self, redact: &dyn Fn(&str) -> String) {
        for answer in self {
            answer.redact_keys(redact);
        }
    }
}

fn parse_harms(raw: &str) -> Result<Vec<HarmAnswer>, String> {
    let json = extract_json_object(raw)?;
    let mut value: Value =
        serde_json::from_str(&json).map_err(|e| format!("The check is not valid JSON: {e}"))?;
    strip_nulls(&mut value);
    let answers = value
        .get_mut("findings")
        .map(Value::take)
        .filter(Value::is_array)
        .ok_or_else(|| "The checker's reply has no list of findings.".to_owned())?;
    serde_json::from_value(answers).map_err(|e| format!("The check does not match the schema: {e}"))
}

/// The second question's answer about one finding.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct ReadingAnswer {
    #[serde(deserialize_with = "lenient_text")]
    key: String,
    reading: Reading,
    #[serde(deserialize_with = "lenient_text")]
    quote: String,
    #[serde(deserialize_with = "lenient_text")]
    source: String,
    #[serde(deserialize_with = "lenient_text")]
    other_reading: String,
}

impl RedactKeys for ReadingAnswer {
    fn redact_keys(&mut self, redact: &dyn Fn(&str) -> String) {
        self.quote = redact(&self.quote);
        self.source = redact(&self.source);
        self.other_reading = redact(&self.other_reading);
    }
}

impl RedactKeys for Vec<ReadingAnswer> {
    fn redact_keys(&mut self, redact: &dyn Fn(&str) -> String) {
        for answer in self {
            answer.redact_keys(redact);
        }
    }
}

fn parse_readings(raw: &str) -> Result<Vec<ReadingAnswer>, String> {
    let json = extract_json_object(raw)?;
    let mut value: Value =
        serde_json::from_str(&json).map_err(|e| format!("The check is not valid JSON: {e}"))?;
    strip_nulls(&mut value);
    let answers = value
        .get_mut("findings")
        .map(Value::take)
        .filter(Value::is_array)
        .ok_or_else(|| "The checker's reply has no list of findings.".to_owned())?;
    serde_json::from_value(answers).map_err(|e| format!("The check does not match the schema: {e}"))
}

/// Run a reviewer and read its reply. What went wrong and every text field of
/// the reply are saved in the report and shown, so both are without the
/// reviewer's keys, whoever words them.
fn run_reviewer<T: RedactKeys>(
    runner: &dyn CommandRunner,
    invocation: &AgentInvocation,
    worktree: &Path,
    parse: fn(&str) -> Result<T, String>,
) -> Result<T, String> {
    runner
        .run(invocation, worktree, REVIEW_TIMEOUT)
        .map_err(|error| invocation.without_keys(&error))
        .and_then(|printed| invocation.parse_reply(&printed, parse))
}

/// Run the checker on each prompt at once, and read each reply. Both errors
/// (including an error inside an exit-0 reply) and parsed text fields are
/// without the checker's keys.
fn ask_checker<T: RedactKeys + Send>(
    context: &AgentContext<'_>,
    agent: ReviewAgentKind,
    stage: settings::Stage,
    worktree: &Path,
    prompts: &[String],
    parse: fn(&str) -> Result<T, String>,
    on_batch_done: &(dyn Fn() + Sync),
) -> Vec<Result<T, String>> {
    std::thread::scope(|threads| {
        let running: Vec<_> = prompts
            .iter()
            .map(|prompt| {
                threads.spawn(move || {
                    let result = settings::invocation(context, agent, stage, prompt).and_then(
                        |invocation| {
                            context
                                .runner
                                .run(&invocation, worktree, CHECK_TIMEOUT)
                                .map_err(|error| invocation.without_keys(&error))
                                .and_then(|printed| invocation.parse_reply(&printed, parse))
                        },
                    );
                    on_batch_done();
                    result
                })
            })
            .collect();
        running
            .into_iter()
            .map(|thread| thread.join().unwrap_or_else(|_| Err("The check panicked.".to_owned())))
            .collect()
    })
}

/// Which findings are follow-ups the user has already dealt with, by id.
/// Reviewers word the same thing differently each time, so a model says
/// which are the same, as it does for the two reviewers' findings.
fn already_decided(
    context: &AgentContext<'_>,
    paths: &Paths,
    worktree: &Path,
    agent: ReviewAgentKind,
    findings: &[&Finding],
) -> HashSet<String> {
    if findings.is_empty() {
        return HashSet::new();
    }
    let mut decisions = follow_ups::decisions(paths, &follow_ups::repository_of(worktree));
    decisions.truncate(MAX_PAIRED);
    if decisions.is_empty() {
        return HashSet::new();
    }
    let new: Vec<RawFinding> = findings.iter().map(|finding| follow_ups::as_raw(finding)).collect();
    let old = follow_ups::decided_as_raw(&decisions);
    let pairs = settings::run(
        context,
        agent,
        settings::Stage::Pairing,
        worktree,
        &prompt::pairing_prompt(&new, &old),
        PAIRING_TIMEOUT,
    )
    .and_then(|printed| parse_pairs(&printed))
    .unwrap_or_else(|_| pair_by_text(&new, &old));
    // One to one, and only what exists, as when reviewers' are paired.
    let mut taken = HashSet::new();
    let mut decided = HashSet::new();
    for (a, b) in pairs {
        if let Some(finding) = findings.get(a)
            && b < old.len()
            && !decided.contains(&finding.id)
            && taken.insert(b)
        {
            decided.insert(finding.id.clone());
        }
    }
    decided
}

/// Why a finding is not shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WithheldAs {
    Minor,
    Nit,
    /// It was there before the change.
    PreExisting,
    /// It is not tied to a line the change touches.
    OutOfScope,
    /// The check could not confirm it, or it is one reviewer's word that
    /// went unchecked with enough of those listed already.
    Unconfirmed,
    /// Only one reviewer reported it, and it is on a line the change left
    /// as it was, beside one it wrote.
    BesideChange,
    /// A follow-up the user has already said what to do about.
    AlreadyDecided,
    /// In a re-review: not tied to a line written since the earlier review,
    /// which covered the rest.
    OutsideFix,
    /// In a re-review: an earlier review's finding that the code no longer
    /// shows, by the checker's reading and the code it quotes.
    Resolved,
}

impl WithheldAs {
    pub const ALL: [WithheldAs; 9] = [
        Self::Resolved,
        Self::Unconfirmed,
        Self::BesideChange,
        Self::Minor,
        Self::Nit,
        Self::PreExisting,
        Self::OutOfScope,
        Self::AlreadyDecided,
        Self::OutsideFix,
    ];

    /// As a count is worded: "3 minor", "1 not tied to the change".
    pub fn label(self) -> &'static str {
        match self {
            Self::Minor => "minor",
            Self::Nit => "style",
            Self::PreExisting => "pre-existing",
            Self::OutOfScope => "not tied to the change",
            Self::Unconfirmed => "not confirmed",
            Self::BesideChange => "from one reviewer, beside the change",
            Self::AlreadyDecided => "already decided as follow-ups",
            Self::OutsideFix => "not about what changed since the last review",
            Self::Resolved => "resolved since the last review",
        }
    }
}

fn lenient_bool<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    Ok(match Value::deserialize(deserializer)? {
        Value::Bool(value) => value,
        Value::String(text) => matches!(loose_key(&text).as_str(), "true" | "yes"),
        _ => false,
    })
}

fn lenient_text<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    Ok(match Value::deserialize(deserializer)? {
        Value::String(text) => text,
        Value::Null => String::new(),
        Value::Array(items) => items
            .iter()
            .map(|item| item.as_str().map_or_else(|| item.to_string(), str::to_owned))
            .collect::<Vec<_>>()
            .join("\n"),
        other => other.to_string(),
    })
}

/// A finding as a reviewer wrote it, read leniently.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct RawFinding {
    #[serde(deserialize_with = "lenient_text")]
    pub title: String,
    #[serde(deserialize_with = "lenient_text")]
    pub file: String,
    #[serde(deserialize_with = "lenient_usize")]
    pub line: usize,
    #[serde(deserialize_with = "lenient_text")]
    pub caused_by_file: String,
    #[serde(deserialize_with = "lenient_usize")]
    pub caused_by_line: usize,
    #[serde(deserialize_with = "lenient_text")]
    pub failure_scenario: String,
    pub consequence: Consequence,
    pub trigger: Trigger,
    pub origin: Origin,
    #[serde(deserialize_with = "lenient_text")]
    pub evidence: String,
    #[serde(deserialize_with = "lenient_text")]
    pub rule: String,
    #[serde(deserialize_with = "lenient_bool")]
    pub security: bool,
    /// From the focused pass: an input traced past a filter, or an output
    /// that skips one. Never read from a reply.
    #[serde(skip)]
    pub focused: bool,
}

/// A finding as the focused pass writes it.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct FocusedFinding {
    #[serde(deserialize_with = "lenient_text")]
    title: String,
    #[serde(deserialize_with = "lenient_text")]
    file: String,
    #[serde(deserialize_with = "lenient_usize")]
    line: usize,
    #[serde(deserialize_with = "lenient_text")]
    input: String,
    #[serde(deserialize_with = "lenient_text")]
    trace: String,
    #[serde(deserialize_with = "lenient_text")]
    consequence: String,
}

impl RedactKeys for RawFinding {
    fn redact_keys(&mut self, redact: &dyn Fn(&str) -> String) {
        self.title = redact(&self.title);
        self.file = redact(&self.file);
        self.caused_by_file = redact(&self.caused_by_file);
        self.failure_scenario = redact(&self.failure_scenario);
        self.evidence = redact(&self.evidence);
        self.rule = redact(&self.rule);
    }
}

impl RedactKeys for Vec<RawFinding> {
    fn redact_keys(&mut self, redact: &dyn Fn(&str) -> String) {
        for finding in self {
            finding.redact_keys(redact);
        }
    }
}

/// What the focused pass printed, as findings a reviewer could have made.
fn parse_focused(raw: &str) -> Result<Vec<RawFinding>, String> {
    let json = extract_json_object(raw)?;
    let mut value: Value = serde_json::from_str(&json)
        .map_err(|e| format!("The focused pass's reply is not valid JSON: {e}"))?;
    strip_nulls(&mut value);
    let findings = value
        .get_mut("findings")
        .map(Value::take)
        .filter(Value::is_array)
        .ok_or_else(|| "The focused pass's reply has no list of findings.".to_owned())?;
    let findings: Vec<FocusedFinding> = serde_json::from_value(findings)
        .map_err(|e| format!("The focused pass's reply does not match the schema: {e}"))?;
    Ok(findings
        .into_iter()
        .filter(|finding| !finding.title.trim().is_empty() && !finding.trace.trim().is_empty())
        .map(|finding| {
            let said = finding.consequence.to_lowercase();
            let leak = ["leak", "secret", "credential", "token", "disclos", "expos", "private"]
                .iter()
                .any(|word| said.contains(word));
            let parts = [
                format!("Input: {}", finding.input.trim()),
                finding.trace.trim().to_owned(),
                finding.consequence.trim().to_owned(),
            ];
            RawFinding {
                title: finding.title,
                caused_by_file: finding.file.clone(),
                caused_by_line: finding.line,
                file: finding.file,
                line: finding.line,
                failure_scenario: parts.join("\n"),
                consequence: if leak {
                    Consequence::SecretLeak
                } else {
                    Consequence::BypassableCheck
                },
                trigger: Trigger::Unusual,
                origin: Origin::Introduced,
                security: true,
                focused: true,
                ..Default::default()
            }
        })
        .collect())
}

/// How the focused pass went.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FocusedRun {
    pub agent: String,
    pub reported: usize,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub error: Option<String>,
    /// The model it was told to use; none is the agent's own default.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub model: Option<String>,
    /// How hard it was told to think.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub effort: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct RawReview {
    #[serde(deserialize_with = "lenient_text")]
    summary: String,
    findings: Vec<RawFinding>,
}

impl RedactKeys for RawReview {
    fn redact_keys(&mut self, redact: &dyn Fn(&str) -> String) {
        self.summary = redact(&self.summary);
        self.findings.redact_keys(redact);
    }
}

/// What a reviewer printed, as a review. A finding with neither a title
/// nor a scenario says nothing and is left out.
fn parse_review(raw: &str) -> Result<RawReview, String> {
    let json = extract_json_object(raw)?;
    let mut value: Value =
        serde_json::from_str(&json).map_err(|e| format!("The review is not valid JSON: {e}"))?;
    strip_nulls(&mut value);
    if !value.get("findings").is_some_and(Value::is_array) {
        return Err("The reviewer's reply has no list of findings.".to_owned());
    }
    let mut review: RawReview = serde_json::from_value(value)
        .map_err(|e| format!("The review does not match the schema: {e}"))?;
    let written = review.findings.len();
    review.findings.retain(|finding| {
        !finding.title.trim().is_empty() || !finding.failure_scenario.trim().is_empty()
    });
    // Findings in some other shape are not a clean review.
    if written > 0 && review.findings.is_empty() {
        return Err("None of the reviewer's findings could be read.".to_owned());
    }
    Ok(review)
}

/// The checker's answers, by the id of the finding each is about. The
/// reply's own `hand_off` is not read: where a finding goes is `decide`'s.
fn parse_checks(raw: &str) -> Result<HashMap<String, Check>, String> {
    #[derive(Deserialize)]
    struct Answer {
        #[serde(default, deserialize_with = "lenient_text")]
        key: String,
        #[serde(flatten)]
        check: Check,
    }
    let json = extract_json_object(raw)?;
    let mut value: Value =
        serde_json::from_str(&json).map_err(|e| format!("The check is not valid JSON: {e}"))?;
    strip_nulls(&mut value);
    let answers = value
        .get_mut("findings")
        .map(Value::take)
        .filter(Value::is_array)
        .ok_or_else(|| "The checker's reply has no list of findings.".to_owned())?;
    let answers: Vec<Answer> = serde_json::from_value(answers)
        .map_err(|e| format!("The check does not match the schema: {e}"))?;
    Ok(answers.into_iter().map(|answer| (answer.key.trim().to_uppercase(), answer.check)).collect())
}

/// Who checks: Claude where it is installed (measured, it found the
/// written intent four times as often as Codex did), else the first reviewer.
fn choose_checker(context: &AgentContext<'_>, reviewers: &[ReviewAgentKind; 2]) -> ReviewAgentKind {
    let installed = ReviewAgentKind::available_agents(context.config, context.resolver);
    if installed.contains(&ReviewAgentKind::Claude) {
        ReviewAgentKind::Claude
    } else {
        reviewers[0]
    }
}

/// What a report says when `other` checked in place of `checker`, which had
/// `reviewed`, or tried to, or was asked to check only.
fn checked_instead(other: ReviewAgentKind, checker: ReviewAgentKind, reviewed: bool) -> String {
    format!(
        "{} checked the findings, because {} did not {}.",
        other.display_name(),
        checker.display_name(),
        if reviewed { "finish its review" } else { "answer" }
    )
}

/// The pairs a pairing reply names, as indices: `{"a":"A1","b":"B2"}` is `(0, 1)`.
fn parse_pairs(raw: &str) -> Result<Vec<(usize, usize)>, String> {
    let json = extract_json_object(raw)?;
    let value: Value =
        serde_json::from_str(&json).map_err(|e| format!("The pairing is not valid JSON: {e}"))?;
    let pairs = value
        .get("pairs")
        .and_then(Value::as_array)
        .ok_or_else(|| "The pairing reply has no list of pairs.".to_owned())?;
    let index = |pair: &Value, key: &str, label: char| -> Option<usize> {
        let text = pair.get(key)?.as_str()?.trim();
        let number =
            text.strip_prefix(label).or_else(|| text.strip_prefix(label.to_ascii_lowercase()))?;
        number.parse::<usize>().ok()?.checked_sub(1)
    };
    let read: Vec<(usize, usize)> = pairs
        .iter()
        .filter_map(|pair| Some((index(pair, "a", 'A')?, index(pair, "b", 'B')?)))
        .collect();
    // Pairs in some other shape are not "no pairs".
    if read.is_empty() && !pairs.is_empty() {
        return Err("None of the pairs could be read.".to_owned());
    }
    Ok(read)
}

/// A finding as the report gives it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Finding {
    /// Set only by the deterministic architecture check. Older reports omit it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub architecture: bool,
    /// `F1`, `F2`, … in the report's order.
    pub id: String,
    pub tier: Tier,
    pub severity: Severity,
    pub title: String,
    pub file: String,
    pub line: usize,
    pub failure_scenario: String,
    pub consequence: Consequence,
    pub trigger: Trigger,
    pub origin: Origin,
    pub evidence: String,
    /// The repository rule it breaks, when it quotes one that is there.
    pub rule: String,
    pub security: bool,
    /// Whether this finding came from (or paired with) the focused pass.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub focused: bool,
    /// Who reported it.
    pub reviewers: Vec<String>,
    /// Both reviewers found it.
    pub corroborated: bool,
    /// The code it quotes is in the file it names.
    pub grounded: bool,
    /// Why it stands where it does.
    pub why: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub withheld_as: Option<WithheldAs>,
    /// What the checker made of it, when it was checked.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub check: Option<Check>,
    /// In a re-review: that an earlier review made it, and how it stands.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub carried: Option<Carried>,
}

/// How one reviewer's run went.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewerRun {
    pub agent: String,
    /// What it says it checked.
    pub summary: String,
    /// How many findings it reported, before anything was decided.
    pub reported: usize,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub error: Option<String>,
    /// The model it was told to use; none is the agent's own default.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub model: Option<String>,
    /// How hard it was told to think.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub effort: Option<String>,
}

/// Which backend and model executed a Change Review stage.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StageExecution {
    /// `"paid"` or `"local_omlx"`.
    pub backend: String,
    /// Agent or server name (e.g. `"Claude"`, `"Codex"`, `"oMLX"`).
    pub provider: String,
    /// Model ID used, when known.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub model: Option<String>,
    /// Reasoning effort used, when known.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub effort: Option<String>,
    /// Loopback endpoint URL for local backends (never includes credentials).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub endpoint: Option<String>,
    /// Set when local oMLX was configured but fell back to paid models.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub fallback_reason: Option<String>,
}

/// Per-stage backend/model provenance recorded in [`ReviewReport`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct StageProvenance {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub standing: Option<StageExecution>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check: Option<StageExecution>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub harm: Option<StageExecution>,
}

/// A finished review.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewReport {
    pub schema_version: u32,
    pub id: String,
    pub worktree: String,
    /// The main checkout of the repository the worktree belongs to, which
    /// cannot be asked of a worktree since removed.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub repository: Option<String>,
    pub base_name: String,
    pub base: String,
    pub head: String,
    pub created_at_ms: u64,
    pub files_changed: usize,
    pub additions: usize,
    pub deletions: usize,
    pub reviewers: Vec<ReviewerRun>,
    /// The pass that tries to get past the change's filters, when it ran.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub focused: Option<FocusedRun>,
    /// Who checked the findings, when anything was checked.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub checker: Option<String>,
    /// Which backend and model executed `Stage::Check` and `Stage::Harm`.
    /// Older reports omit it.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub stages: Option<StageProvenance>,
    /// What the change was requested to do, when supplied.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub request: Option<String>,
    /// How the review was invoked (`mcp`, `cli`, `app`).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub invoked_by: Option<String>,
    /// The tracked files as they were when reviewed, uncommitted work
    /// included, as a git tree: what a later review measures the fix from.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub reviewed_tree: Option<String>,
    /// Whether the whole change was reviewed or only what was edited since
    /// an earlier review, and what that round did. Older reports have none.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub round: Option<Round>,
    /// Recorded harm-ranking stage inputs (identifiers, batch membership and
    /// answer status only; no source text), for exact offline evaluation replay.
    /// Older reports omit it.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub harm_stage: Option<HarmStageRecord>,
    /// To fix first, then to ask about, then what is withheld.
    pub findings: Vec<Finding>,
    /// What a reader should know about how far the review reached.
    pub notes: Vec<String>,
}

impl ReviewReport {
    pub fn in_tier(&self, tier: Tier) -> impl Iterator<Item = &Finding> {
        self.findings.iter().filter(move |finding| finding.tier == tier)
    }

    /// How many findings are withheld, by reason, leaving out the empty ones.
    pub fn withheld_counts(&self) -> Vec<(WithheldAs, usize)> {
        WithheldAs::ALL
            .into_iter()
            .map(|kind| {
                (kind, self.findings.iter().filter(|f| f.withheld_as == Some(kind)).count())
            })
            .filter(|(_, count)| *count > 0)
            .collect()
    }
}

/// What to review and how.
#[derive(Clone, Default)]
pub struct ReviewRequest<'a> {
    /// What the change is measured against. Trunk when `None`.
    pub base: Option<&'a str>,
    /// What the change is for, in the words of whoever asked for it.
    pub request: Option<&'a str>,
    /// Who reviews: one or two agents. Chosen from those installed when empty.
    pub reviewers: Vec<ReviewAgentKind>,
    /// The id the report is saved under, from [`new_review_id`], for a
    /// caller that has to name the review before it is done.
    pub id: Option<&'a str>,
    /// How this review was invoked (`mcp`, `cli`, `app`), for display in the UI.
    /// When `None`, derived from `source` when known.
    pub invoked_by: Option<&'a str>,
    /// Where the review was started from (CLI, MCP, app), for opt-in statistics.
    pub source: ReviewSource,
    /// Review the whole change even when an earlier review of it is saved.
    pub full: bool,
    /// Explicit earlier report to re-review against instead of looking up the
    /// latest saved report for `worktree` (used by PR Auto-Review, which runs
    /// inside an ephemeral detached worktree).
    pub previous_report: Option<&'a ReviewReport>,
    /// Optional cancellation flag checked between stages.
    pub cancel: Option<&'a AtomicBool>,
    /// When `true`, skip writing the report, snapshot, and in-progress file
    /// under `change-reviews/` (used by PR Auto-Review, which stores its own
    /// reports under `pr-auto-reviews/`).
    pub skip_report_save: bool,
    /// Optional callback invoked with a short human-readable stage label as
    /// the review advances.
    pub on_stage: Option<&'a (dyn Fn(&str) + Send + Sync)>,
    /// Opt-in, dev-only capture of accepted reviewer pairs into an isolated
    /// evaluation directory. Disabled by default (`None`); never enabled by
    /// live review entry points.
    pub eval_capture: Option<EvalCaptureConfig>,
    /// Optional per-run override for the Change Review backend (`None` reads
    /// `context.config.change_review_backend()`).
    pub backend_override: Option<ChangeReviewBackend>,
}

impl std::fmt::Debug for ReviewRequest<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReviewRequest")
            .field("base", &self.base)
            .field("request", &self.request)
            .field("reviewers", &self.reviewers)
            .field("id", &self.id)
            .field("invoked_by", &self.invoked_by)
            .field("source", &self.source)
            .field("full", &self.full)
            .field("has_previous_report", &self.previous_report.is_some())
            .field("has_cancel", &self.cancel.is_some())
            .field("skip_report_save", &self.skip_report_save)
            .field("has_eval_capture", &self.eval_capture.is_some())
            .field("backend_override", &self.backend_override)
            .finish()
    }
}

/// Two reviewers: the ones named, else Claude and Codex if both are
/// installed, else the one there is, twice (two samples of one reviewer
/// still find more than one does).
///
/// Antigravity reviews only when named: run headless it is given no
/// read-only mode, so on an installation set to accept edits it could
/// change the files under review.
fn choose_reviewers(
    context: &AgentContext<'_>,
    named: &[ReviewAgentKind],
) -> Result<[ReviewAgentKind; 2], String> {
    let pool = if named.is_empty() {
        ReviewAgentKind::available_agents(context.config, context.resolver)
            .into_iter()
            .filter(|agent| !matches!(agent, ReviewAgentKind::Antigravity | ReviewAgentKind::Vibe))
            .collect()
    } else {
        named.to_vec()
    };
    match pool.as_slice() {
        [] => {
            Err("No agent to review with: Claude or Codex must be installed. (Antigravity reviews only when named with --agent antigravity: it cannot be held to reading.)"
                .to_owned())
        }
        [only] => Ok([*only, *only]),
        [first, second, ..] => Ok([*first, *second]),
    }
}

const REVIEWS_DIR: &str = "change-reviews";

fn reviews_dir(paths: &Paths) -> PathBuf {
    paths.root().join(REVIEWS_DIR)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

pub fn save_report(paths: &Paths, report: &ReviewReport) -> Result<(), String> {
    let json = serde_json::to_vec_pretty(report).map_err(|e| e.to_string())?;
    if !valid_id(&report.id) {
        return Err(format!("'{}' is not a review's id.", report.id));
    }
    // It quotes the user's source: for their eyes only.
    write_atomic_private_under(paths.root(), &[REVIEWS_DIR], &format!("{}.json", report.id), &json)
        .map(|_| ())
        .map_err(|e| format!("The review could not be saved: {e}"))
}

/// Strip any peer finding-ID references from saved harm explanations on load
/// without rewriting files on disk or altering tier/harm decisions.
pub(super) fn sanitize_report_harm_why(report: &mut ReviewReport) {
    for finding in &mut report.findings {
        if let Some(check) = &mut finding.check {
            check.harm_why = decide::standalone_harm_why(&check.harm_why);
        }
    }
}

pub fn load_report(paths: &Paths, id: &str) -> Result<ReviewReport, String> {
    if !valid_id(id) {
        return Err(format!("'{id}' is not a review's id."));
    }
    let bytes = std::fs::read(reviews_dir(paths).join(format!("{id}.json")))
        .map_err(|_| format!("There is no review {id}."))?;
    let mut report: ReviewReport = serde_json::from_slice(&bytes)
        .map_err(|e| format!("Review {id} could not be read: {e}"))?;
    sanitize_report_harm_why(&mut report);
    Ok(report)
}

/// A new report's id. One process can start several in a millisecond.
pub fn new_review_id() -> String {
    static STARTED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let nth = STARTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let ordinal = if nth == 0 { String::new() } else { format!("-{nth:x}") };
    format!("cr-{:x}-{:x}{ordinal}", crate::time::now_ms(), std::process::id())
}

/// Review the change in `worktree` and save the report.
pub fn run_review(
    context: &AgentContext<'_>,
    paths: &Paths,
    worktree: &Path,
    request: &ReviewRequest<'_>,
) -> Result<ReviewReport, String> {
    let started = Instant::now();
    let telemetry_enabled = context.config.review_telemetry_enabled();
    match run_review_inner(context, paths, worktree, request, started, telemetry_enabled) {
        Ok(report) => Ok(report),
        Err(error) => {
            if telemetry_enabled {
                let _ = review_stats::append_telemetry(
                    paths,
                    &ReviewTelemetryEvent::ChangeReviewFailed {
                        worktree: worktree.to_string_lossy().into_owned(),
                        source: request.source,
                        duration_ms: started.elapsed().as_millis() as u64,
                        error_kind: review_stats::classify_error(&error),
                        ts_ms: crate::time::now_ms(),
                    },
                );
            }
            Err(error)
        }
    }
}

fn run_review_inner(
    context: &AgentContext<'_>,
    paths: &Paths,
    worktree: &Path,
    request: &ReviewRequest<'_>,
    started: Instant,
    telemetry_enabled: bool,
) -> Result<ReviewReport, String> {
    let check_cancelled = || -> Result<(), String> {
        if request.cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            Err(CANCELLED_ERROR.to_owned())
        } else {
            Ok(())
        }
    };
    let report_stage = |label: &str| {
        if let Some(cb) = request.on_stage {
            cb(label);
        }
    };
    // F14/F11/F10/F12/F5/F8: migrate and scrub any legacy plaintext
    // `changeReviewLocalOmlx.apiKey` at Change Review entry (before checking
    // cancellation) and keep both the resolved key and matching disk config
    // snapshot so later local preflight never pairs a rotated credential with
    // an entry-frozen endpoint.
    let migrated_entry = if context.config.legacy_change_review_local_omlx_api_key.is_some() {
        let (key, cfg) = maybe_migrate_and_scrub_legacy_omlx_api_key(context, paths);
        cfg.map(|config| EntryOmlxSnapshot { key, config })
    } else {
        None
    };
    check_cancelled()?;
    if let Some(capture) = &request.eval_capture {
        capture.validate(paths.root(), worktree, request.full)?;
    }
    report_stage("Preparing diff");
    let review_id = request.id.filter(|id| valid_id(id)).map_or_else(new_review_id, str::to_owned);
    let invoked_by = request.invoked_by.or(match request.source {
        ReviewSource::Cli => Some("cli"),
        ReviewSource::Mcp => Some("mcp"),
        ReviewSource::App => Some("app"),
        ReviewSource::Other => None,
    });
    let git = context
        .resolver
        .resolve("git", context.config.git_path.as_deref())
        .map_err(|e| format!("git is not available: {e}"))?;
    let tracker_root = scope::repo_root(worktree, &git).unwrap_or_else(|| worktree.to_path_buf());
    let tracker = (!request.skip_report_save).then(|| {
        progress::ProgressTracker::start(paths, review_id.clone(), &tracker_root, invoked_by)
    });
    let update_tracker = |f: &dyn Fn(&mut progress::ReviewProgress)| {
        if let Some(t) = &tracker {
            t.update(f);
        }
    };

    let scope = ChangeScope::collect(worktree, &git, request.base)?;
    if let Some(capture) = &request.eval_capture {
        capture.validate(paths.root(), &scope.worktree, request.full)?;
    }
    check_cancelled()?;
    let arch_violations = crate::arch::check::review_diff(
        &scope.worktree,
        &scope.base,
        &paths.root().join("cache"),
        &git,
    )
    .map_err(|e| format!("Architecture check failed: {e}"))?;
    let mut review_snapshot =
        (!request.skip_report_save).then(|| snapshot::capture_initial_snapshot(&review_id, &scope));
    // What this review is of, for the next one to measure the fix from.
    let reviewed_tree = scope::reviewed_tree(&scope.worktree, &git);
    // A change reviewed before is reviewed again only where it was edited
    // since (`rereview`); otherwise the report says why all of it was.
    let had_prior_review_for_base =
        request.previous_report.is_some_and(|prior| prior.base == scope.base)
            || page::latest_report(paths, &scope.worktree.to_string_lossy())
                .is_some_and(|prior| prior.base == scope.base);
    let (earlier, full_because) =
        match rereview::earlier(paths, &scope, &git, request.full, request.previous_report) {
            Ok(earlier) => (Some(earlier), None),
            Err(why) => (None, Some(why)),
        };
    let fix = earlier.as_ref().map(|earlier| &earlier.fix);
    // With nothing edited since, there is nothing to review again.
    let idle = fix.is_some_and(|fix| fix.files.is_empty());
    let mut owed = earlier.as_ref().map(|earlier| rereview::obligations(paths, earlier));
    // A re-review is of the same change, for the same request.
    let inherited = earlier.as_ref().and_then(|earlier| earlier.report.request.clone());
    let request = &ReviewRequest {
        request: request.request.filter(|text| !text.trim().is_empty()).or(inherited.as_deref()),
        ..request.clone()
    };
    let agents = choose_reviewers(context, &request.reviewers)?;
    let has_request = request.request.is_some_and(|text| !text.trim().is_empty());
    let request_truncated =
        request.request.is_some_and(|text| text.trim().chars().count() > prompt::MAX_REQUEST_CHARS);
    // What the earlier review found and this one still shows: reviewers of
    // the edit are told, so as not to report it again in other words.
    let known: Vec<&Finding> = owed
        .iter()
        .flat_map(|owed| owed.asked.iter().chain(&owed.kept))
        .filter(|finding| finding.tier != Tier::Withheld)
        .collect();
    let prompt = match fix {
        Some(fix) => prompt::rereview_prompt(&scope, fix, request.request, &known),
        None => prompt::review_prompt(&scope, request.request),
    };
    // The repository's root, wherever in it the review was asked for.
    let worktree: &Path = &scope.worktree;

    // One agent reviewing twice is still two reviewers, told apart by number.
    let names: Vec<String> = if agents[0] == agents[1] {
        (1..=2).map(|run| format!("{} {run}", agents[0].display_name())).collect()
    } else {
        agents.iter().map(|agent| agent.display_name().to_owned()).collect()
    };

    // Both at once, each knowing nothing of the other.
    let invocations: Vec<Result<AgentInvocation, String>> = agents
        .iter()
        .map(|agent| settings::invocation(context, *agent, settings::Stage::Review, &prompt))
        .collect();
    let runner = context.runner;
    // Beside them, where Codex is a reviewer, Codex makes one pass that
    // only tries to get past the filters the change adds and to find an
    // output that skips one. Measured, general review misses those and
    // this finds most of them; Claude asked the same found none.
    let focused_for =
        agents.iter().rposition(|agent| *agent == ReviewAgentKind::Codex).filter(|_| !idle);
    let focused_prompt = focused_for.map(|_| match fix {
        Some(fix) => prompt::focused_fix_prompt(&scope, fix, &known),
        None => prompt::focused_prompt(&scope),
    });
    // How the earlier findings stand is asked of the checker while the
    // reviewers run: neither needs the other's answer.
    let mut checker_agent = choose_checker(context, &agents);
    let effective_backend =
        request.backend_override.unwrap_or_else(|| context.config.change_review_backend());
    let mut notes = Vec::new();
    let mut local_client: Option<local_omlx::LocalOmlxClient> = None;
    let mut local_preflight_done = false;
    let mut local_fallback_reason: Option<String> = None;
    let standing_prompts: Vec<String> = match (fix, &owed) {
        (Some(fix), Some(owed)) => owed
            .asked
            .chunks(CHECK_BATCH)
            .map(|batch| {
                prompt::standing_prompt(&scope, fix, &batch.iter().collect::<Vec<&Finding>>())
            })
            .collect(),
        _ => Vec::new(),
    };
    if !standing_prompts.is_empty() && effective_backend == ChangeReviewBackend::LocalOmlx {
        local_preflight_done = true;
        match preflight_local_omlx(context, paths, migrated_entry.as_ref()) {
            Ok(client) => local_client = Some(client),
            Err(err) => {
                notes.push(format!(
                    "Local oMLX ({} at {}) was unavailable ({}); fell back to paid frontier models for standing checks, Stage::Check, and Stage::Harm.",
                    err.model, err.endpoint, err.reason,
                ));
                local_fallback_reason = Some(err.reason);
            }
        }
    }
    let local_standing_setup = if !standing_prompts.is_empty()
        && let (Some(client), Some(fix_scope), Some(owed_ref)) =
            (local_client.as_ref(), fix, owed.as_ref())
    {
        let tools_res = local_omlx::LocalSnapshotTools::new(
            &scope.worktree,
            &scope.base,
            fix_scope.since.as_deref(),
            &git,
        );
        let jobs: Vec<(Vec<String>, String)> = owed_ref
            .asked
            .chunks(CHECK_BATCH)
            .map(|batch| {
                let refs: Vec<&Finding> = batch.iter().collect();
                let expected_keys: Vec<String> = refs.iter().map(|f| f.id.clone()).collect();
                let context_bundle = match &tools_res {
                    Ok(tools_exec) => prompt::local_check_context_bundle(
                        &scope,
                        Some(fix_scope),
                        &git,
                        |rel| tools_exec.is_clean_filtered(rel),
                        |rel, start, end| {
                            tools_exec
                                .read_file(local_omlx::SnapshotSide::Head, rel, start, Some(end))
                                .ok()
                        },
                        &refs,
                    ),
                    Err(_) => String::new(),
                };
                let initial_prompt =
                    prompt::local_standing_prompt(&scope, fix_scope, &refs, &context_bundle);
                (expected_keys, initial_prompt)
            })
            .collect();
        Some((client.clone(), tools_res, jobs))
    } else {
        None
    };
    let standing_ran_local = local_standing_setup.is_some();
    let focused_task_index = focused_prompt.as_ref().map(|_| names.len());
    update_tracker(&|p| {
        p.worktree = worktree.to_string_lossy().into_owned();
        p.base_name = Some(scope.base_name.clone());
        p.files_changed = scope.files.len();
        p.additions = scope.additions();
        p.deletions = scope.deletions();
        p.stage = progress::ReviewStage::Reviewing;
        p.reviewers = names
            .iter()
            .map(|name| progress::ReviewerTaskProgress {
                label: name.clone(),
                state: progress::TaskState::Running,
                reported: 0,
                error: None,
            })
            .collect();
        if focused_prompt.is_some() {
            p.reviewers.push(progress::ReviewerTaskProgress {
                label: format!("{} (filter pass)", ReviewAgentKind::Codex.display_name()),
                state: progress::TaskState::Running,
                reported: 0,
                error: None,
            });
        }
        p.detail = Some(match (&earlier, fix) {
            (Some(earlier), Some(fix)) => format!(
                "Re-review: {} files (+{} −{}) edited since review {}",
                fix.files.len(),
                fix.additions(),
                fix.deletions(),
                earlier.report.id,
            ),
            _ => format!(
                "{} files (+{} −{}) against {}",
                scope.files.len(),
                scope.additions(),
                scope.deletions(),
                scope.base_name,
            ),
        });
    });

    check_cancelled()?;
    report_stage(&format!("Reviewing ({})", names.join(" & ")));
    let tracker_ref = tracker.as_ref();
    let reviewers_started = Instant::now();
    let (replies, focused, mut standings): (Vec<(Result<RawReview, String>, u64)>, _, _) =
        std::thread::scope(|threads| {
            let standing_prompts = &standing_prompts;
            let local_standing_setup = &local_standing_setup;
            let cancel_flag = request.cancel;
            let standings = threads.spawn(move || {
                if let Some((client, tools_res, jobs)) = local_standing_setup {
                    // Sequential execution (concurrency = 1) on local oMLX while
                    // paid cloud Discovery reviewers run in parallel.
                    let mut out = Vec::with_capacity(jobs.len());
                    for (expected_keys, initial_prompt) in jobs {
                        if cancel_flag.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                            out.push(Err(CANCELLED_ERROR.to_owned()));
                            continue;
                        }
                        let res = match tools_res {
                            Ok(tools_exec) => client
                                .run_standing_batch(
                                    tools_exec,
                                    initial_prompt,
                                    expected_keys,
                                    cancel_flag,
                                )
                                .map(|items| {
                                    items.into_iter().map(standing_from_local_answer).collect()
                                }),
                            Err(err) => Err(err.clone()),
                        };
                        out.push(res);
                    }
                    out
                } else {
                    ask_checker(
                        context,
                        checker_agent,
                        settings::Stage::Check,
                        worktree,
                        standing_prompts,
                        rereview::parse_standings,
                        &|| {},
                    )
                }
            });
            let focused = focused_prompt.as_deref().map(|prompt| {
                threads.spawn(move || {
                    let t0 = Instant::now();
                    let stage = settings::Stage::Review;
                    let result =
                        settings::invocation(context, ReviewAgentKind::Codex, stage, prompt)
                            .and_then(|inv| run_reviewer(runner, &inv, worktree, parse_focused));
                    if let (Some(idx), Some(t)) = (focused_task_index, tracker_ref) {
                        t.update(|p| {
                            if let Some(task) = p.reviewers.get_mut(idx) {
                                match &result {
                                    Ok(found) => {
                                        task.state = progress::TaskState::Done;
                                        task.reported = found.len();
                                    }
                                    Err(err) => {
                                        task.state = progress::TaskState::Failed;
                                        task.error = Some(err.clone());
                                    }
                                }
                            }
                        });
                    }
                    (result, t0.elapsed().as_millis() as u64)
                })
            });
            let running: Vec<_> = invocations
                .iter()
                .enumerate()
                .map(|(idx, invocation)| {
                    threads.spawn(move || {
                        let t0 = Instant::now();
                        let result = if idle {
                            Ok(RawReview::default())
                        } else {
                            invocation
                                .as_ref()
                                .map_err(Clone::clone)
                                .and_then(|inv| run_reviewer(runner, inv, worktree, parse_review))
                        };
                        if let Some(t) = tracker_ref {
                            t.update(|p| {
                                if let Some(task) = p.reviewers.get_mut(idx) {
                                    match &result {
                                        Ok(review) => {
                                            task.state = progress::TaskState::Done;
                                            task.reported = review.findings.len();
                                        }
                                        Err(err) => {
                                            task.state = progress::TaskState::Failed;
                                            task.error = Some(err.clone());
                                        }
                                    }
                                }
                            });
                        }
                        (result, t0.elapsed().as_millis() as u64)
                    })
                })
                .collect();
            let replies = running
                .into_iter()
                .map(|thread| {
                    thread
                        .join()
                        .unwrap_or_else(|_| (Err("The reviewer's run panicked.".to_owned()), 0))
                })
                .collect();
            let focused = focused.map(|thread| {
                thread.join().unwrap_or_else(|_| (Err("The focused pass panicked.".to_owned()), 0))
            });
            let standings = standings.join().unwrap_or_default();
            (replies, focused, standings)
        });
    let reviewers_duration_ms = reviewers_started.elapsed().as_millis() as u64;
    check_cancelled()?;

    if let [(Err(first), _), (Err(second), _)] = replies.as_slice() {
        return Err(if first == second {
            format!("Neither reviewer finished: {first}")
        } else {
            format!("Neither reviewer finished. {}: {first} {}: {second}", names[0], names[1])
        });
    }

    // An agent that could not finish its own review (one that is installed but
    // not signed in, as on an SSH host) is not relied on for the rest of it:
    // everything found would be reported unchecked.
    let mut asked_first = agents[0];
    let mut other_checker_because = None;
    let finished = |agent: ReviewAgentKind| {
        agents.iter().zip(&replies).filter(|(kind, _)| **kind == agent).any(|(_, r)| r.0.is_ok())
    };
    let stand_in = agents.iter().copied().find(|agent| finished(*agent));
    // Who said how the earlier findings stand, which may be the first choice
    // still when another does the rest.
    let mut standings_by = checker_agent;
    if let Some(other) = stand_in {
        if !finished(asked_first) {
            asked_first = other;
        }
        let no_paid_standing =
            !standing_ran_local && !standings.is_empty() && standings.iter().all(Result::is_err);
        // One that was not asked to review is known to be out of reach only
        // when it answers nothing.
        let reviewed = agents.contains(&checker_agent);
        if if reviewed { !finished(checker_agent) } else { no_paid_standing } {
            other_checker_because = Some(checked_instead(other, checker_agent, reviewed));
            checker_agent = other;
            if no_paid_standing {
                standings_by = other;
                standings = ask_checker(
                    context,
                    checker_agent,
                    settings::Stage::Check,
                    worktree,
                    &standing_prompts,
                    rereview::parse_standings,
                    &|| {},
                );
                check_cancelled()?;
            }
        }
    }
    let mut stage_standing_exec: Option<StageExecution> = None;
    let mut standings_checker_label: Option<String> = None;
    if !standing_prompts.is_empty() {
        if standing_ran_local {
            let local_model = local_client
                .as_ref()
                .map(|c| c.model().to_owned())
                .unwrap_or_else(|| context.config.change_review_local_omlx_model());
            let local_endpoint = local_client
                .as_ref()
                .map(|c| c.endpoint().to_owned())
                .unwrap_or_else(|| context.config.change_review_local_omlx_endpoint());
            let failed_indices: Vec<usize> = standings
                .iter()
                .enumerate()
                .filter_map(|(idx, r)| r.is_err().then_some(idx))
                .collect();
            if failed_indices.len() == standings.len() {
                check_cancelled()?;
                let first_err = standings
                    .iter()
                    .find_map(|r| r.as_ref().err())
                    .cloned()
                    .unwrap_or_else(|| "unknown error".to_owned());
                notes.push(format!(
                    "Local oMLX ({local_model} at {local_endpoint}) failed during re-review standing checks ({first_err}); fell back to paid frontier models for standing checks, Stage::Check, and Stage::Harm.",
                ));
                local_fallback_reason = Some(first_err.clone());
                local_client = None;
                standings_by = checker_agent;
                standings = ask_checker(
                    context,
                    checker_agent,
                    settings::Stage::Check,
                    worktree,
                    &standing_prompts,
                    rereview::parse_standings,
                    &|| {},
                );
                if let Some(other) = stand_in
                    && !agents.contains(&checker_agent)
                    && standings.iter().all(Result::is_err)
                {
                    check_cancelled()?;
                    other_checker_because = Some(checked_instead(other, checker_agent, false));
                    checker_agent = other;
                    standings_by = other;
                    standings = ask_checker(
                        context,
                        checker_agent,
                        settings::Stage::Check,
                        worktree,
                        &standing_prompts,
                        rereview::parse_standings,
                        &|| {},
                    );
                }
                check_cancelled()?;
                let run_settings = settings::for_agent(standings_by, settings::Stage::Check);
                stage_standing_exec = Some(StageExecution {
                    backend: "paid".to_owned(),
                    provider: standings_by.display_name().to_owned(),
                    model: run_settings.model,
                    effort: run_settings.effort,
                    endpoint: None,
                    fallback_reason: Some(first_err),
                });
                standings_checker_label = Some(standings_by.display_name().to_owned());
            } else if !failed_indices.is_empty() {
                check_cancelled()?;
                let first_err = failed_indices
                    .iter()
                    .find_map(|&idx| standings[idx].as_ref().err())
                    .cloned()
                    .unwrap_or_else(|| "unknown error".to_owned());
                let retry_prompts: Vec<String> =
                    failed_indices.iter().map(|&idx| standing_prompts[idx].clone()).collect();
                let mut retried = ask_checker(
                    context,
                    checker_agent,
                    settings::Stage::Check,
                    worktree,
                    &retry_prompts,
                    rereview::parse_standings,
                    &|| {},
                );
                if let Some(other) = stand_in
                    && !agents.contains(&checker_agent)
                    && retried.iter().all(Result::is_err)
                {
                    check_cancelled()?;
                    other_checker_because = Some(checked_instead(other, checker_agent, false));
                    checker_agent = other;
                    retried = ask_checker(
                        context,
                        checker_agent,
                        settings::Stage::Check,
                        worktree,
                        &retry_prompts,
                        rereview::parse_standings,
                        &|| {},
                    );
                }
                check_cancelled()?;
                let paid_answered = failed_indices.iter().zip(&retried).any(|(&idx, res)| {
                    let Some(batch_findings) =
                        owed.as_ref().and_then(|o| o.asked.chunks(CHECK_BATCH).nth(idx))
                    else {
                        return false;
                    };
                    res.as_ref().is_ok_and(|items| {
                        items.iter().any(|ans| {
                            batch_findings
                                .iter()
                                .any(|f| ans.key.trim().eq_ignore_ascii_case(&f.id))
                        })
                    })
                });
                for (&idx, res) in failed_indices.iter().zip(retried) {
                    standings[idx] = res;
                }
                notes.push(format!(
                    "Local oMLX ({local_model} at {local_endpoint}) failed on {} of {} standing check batch(es) ({first_err}); retried those batch(es) on paid frontier model ({}).",
                    failed_indices.len(),
                    standings.len(),
                    checker_agent.display_name(),
                ));
                stage_standing_exec = Some(StageExecution {
                    backend: "local_omlx".to_owned(),
                    provider: "oMLX".to_owned(),
                    model: Some(local_model.clone()),
                    effort: Some(local_omlx::CHECK_REASONING_EFFORT.to_owned()),
                    endpoint: Some(local_endpoint),
                    fallback_reason: Some(format!(
                        "{} of {} batches retried on paid ({}): {first_err}",
                        failed_indices.len(),
                        standings.len(),
                        checker_agent.display_name()
                    )),
                });
                standings_checker_label = Some(if paid_answered {
                    format!("oMLX ({local_model}) + {}", checker_agent.display_name())
                } else {
                    format!("oMLX ({local_model})")
                });
            } else {
                stage_standing_exec = Some(StageExecution {
                    backend: "local_omlx".to_owned(),
                    provider: "oMLX".to_owned(),
                    model: Some(local_model.clone()),
                    effort: Some(local_omlx::CHECK_REASONING_EFFORT.to_owned()),
                    endpoint: Some(local_endpoint),
                    fallback_reason: None,
                });
                standings_checker_label = Some(format!("oMLX ({local_model})"));
            }
        } else {
            let run_settings = settings::for_agent(standings_by, settings::Stage::Check);
            stage_standing_exec = Some(StageExecution {
                backend: "paid".to_owned(),
                provider: standings_by.display_name().to_owned(),
                model: run_settings.model,
                effort: run_settings.effort,
                endpoint: None,
                fallback_reason: local_fallback_reason.clone(),
            });
            standings_checker_label = Some(standings_by.display_name().to_owned());
        }
    }
    if request_truncated {
        notes.push(format!(
            "The request is longer than the reviewers are shown: they saw its first {} characters.",
            prompt::MAX_REQUEST_CHARS
        ));
    }
    let mut runs = Vec::new();
    let mut reviewer_stats = Vec::new();
    let mut raw: Vec<Vec<RawFinding>> = Vec::new();
    let settings_of = |agent| settings::for_agent(agent, settings::Stage::Review);
    for (((reply, duration_ms), name), kind) in
        replies.into_iter().zip(&names).zip(agents.iter().copied())
    {
        let (summary, findings, error) = match reply {
            Ok(review) => (review.summary.trim().to_owned(), review.findings, None),
            Err(error) => (String::new(), Vec::new(), Some(error)),
        };
        if error.is_some() {
            notes.push(format!(
                "{name} did not finish, so this is one reviewer's review: nothing in it was found by both."
            ));
        }
        reviewer_stats.push(ChangeReviewerStat {
            agent: name.clone(),
            reported: findings.len(),
            duration_ms,
            succeeded: error.is_none(),
            error_kind: error.as_deref().map(review_stats::classify_error),
        });
        runs.push(ReviewerRun {
            agent: name.clone(),
            summary,
            reported: findings.len(),
            error,
            model: settings_of(kind).model,
            effort: settings_of(kind).effort,
        });
        raw.push(findings);
    }
    // What the focused pass found joins that reviewer's findings, so that
    // the other reviewer's can be paired with it.
    let mut focused_duration_ms = 0u64;
    let focused = focused_for.zip(focused).map(|(reviewer, (reply, duration_ms))| {
        focused_duration_ms = duration_ms;
        let agent = ReviewAgentKind::Codex.display_name().to_owned();
        let codex = settings::for_agent(ReviewAgentKind::Codex, settings::Stage::Review);
        match reply {
            Ok(findings) => {
                let reported = findings.len();
                raw[reviewer].extend(findings);
                FocusedRun { agent, reported, error: None, effort: codex.effort.clone(), model: codex.model.clone() }
            }
            Err(error) => {
                notes.push(
                    "The pass that tries to get past the change's filters and follow its outputs did not finish. If the change filters, redacts or validates anything, that part has had a general review only."
                        .to_owned(),
                );
                FocusedRun { agent, reported: 0, error: Some(error), effort: codex.effort.clone(), model: codex.model.clone() }
            }
        }
    });

    // Which findings are the same defect: asked of a model, checked in
    // `decide`, and worked out from the text when the model fails.
    let pairing_started = Instant::now();
    let (pairs, pairing_mode) = if raw[0].is_empty() || raw[1].is_empty() {
        (Vec::new(), "skipped")
    } else if raw[0].len() > MAX_PAIRED || raw[1].len() > MAX_PAIRED {
        notes.push(format!(
            "A reviewer reported more than {MAX_PAIRED} findings, so the two reviewers' findings were matched by their wording. Fewer may be marked as found by both than should be."
        ));
        (pair_by_text(&raw[0], &raw[1]), "text_fallback_cap")
    } else {
        update_tracker(&|p| {
            p.stage = progress::ReviewStage::Pairing;
            p.findings_so_far = raw[0].len() + raw[1].len();
            p.detail = Some(format!("Comparing {} and {} findings", raw[0].len(), raw[1].len()));
        });
        report_stage("Comparing reviewer findings");
        let asked = settings::run(
            context,
            agents[0],
            settings::Stage::Pairing,
            worktree,
            &prompt::pairing_prompt(&raw[0], &raw[1]),
            PAIRING_TIMEOUT,
        )
        .and_then(|printed| parse_pairs(&printed));
        match asked {
            Ok(pairs) => (pairs, "model"),
            Err(_) => {
                notes.push(
                    "The reviewers' findings were matched by their wording, because the step that compares them failed. Fewer may be marked as found by both than should be."
                        .to_owned(),
                );
                (pair_by_text(&raw[0], &raw[1]), "text_fallback_error")
            }
        }
    };
    let pairing_duration_ms =
        if pairing_mode == "skipped" { 0 } else { pairing_started.elapsed().as_millis() as u64 };
    let pairs_found = pairs.len();

    // In a re-review a finding must be tied to the edit, as in a whole
    // review it must be tied to the change.
    let mut sources = Sources::new(fix.unwrap_or(&scope));
    let mut assessed: Vec<Vec<Assessed>> = Vec::new();
    for (reviewer, findings) in raw.into_iter().enumerate() {
        assessed.push(
            findings
                .into_iter()
                .map(|f| {
                    let mut assessed = assess(&mut sources, f, reviewer, has_request);
                    if fix.is_some() {
                        decide::outside_fix(&mut assessed);
                    }
                    assessed
                })
                .collect(),
        );
    }
    // How the earlier findings stand, by the checker's answers.
    let mut standings_answered = false;
    if let Some(owed) = &mut owed {
        let unanswered = rereview::settle(&mut owed.asked, standings, &mut sources);
        standings_answered = unanswered < owed.asked.len();
        if unanswered > 0 {
            notes.push(format!(
                "{} from the earlier review {} not checked again, because that step did not finish for {}: {} carried forward as still open. Check each against the code before changing anything for it.",
                if unanswered == 1 { "One finding".to_owned() } else { format!("{unanswered} findings") },
                if unanswered == 1 { "was" } else { "were" },
                if unanswered == 1 { "it" } else { "them" },
                if unanswered == 1 { "it is" } else { "they are" },
            ));
        }
    }
    // What the checker quotes may be anywhere in the change.
    let mut sources = Sources::new(&scope);
    let (mut findings, accepted_pair_tracks) = if request.eval_capture.is_some() {
        decide::decide_tracking(&assessed[0], &assessed[1], &pairs, &names)
    } else {
        (decide::decide(&assessed[0], &assessed[1], &pairs, &names), Vec::new())
    };

    let mut deterministic: Vec<_> = arch_violations
        .into_iter()
        .enumerate()
        .map(|(i, v)| architecture::finding(v, format!("F{}", findings.len() + i + 1)))
        .collect();
    deterministic.append(&mut findings);
    let mut findings = deterministic;

    // What passed the rules is checked against the code, in batches at once.
    let to_check: Vec<&Finding> =
        findings.iter().filter(|finding| finding.tier == Tier::Fix).take(MAX_CHECKED).collect();
    // So is what they withheld as not the change's, to be offered as
    // follow-ups: nobody is asked about a claim no one has looked into.
    // Only as many as can be matched against past decisions with the rest,
    // so that nothing checked has missed that match.
    let mut to_follow: Vec<&Finding> = findings
        .iter()
        .filter(|finding| decide::may_be_follow_up(finding))
        .take(MAX_PAIRED.saturating_sub(to_check.len()))
        .collect();
    let may_be_old: Vec<&Finding> = to_check.iter().chain(&to_follow).copied().collect();
    let decided = already_decided(context, paths, worktree, asked_first, &may_be_old);
    // What the user has dealt with is checked last, if there is room, so
    // that it does not keep something new from being offered.
    to_follow.sort_by_key(|finding| decided.contains(&finding.id));
    to_follow.truncate(MAX_FOLLOW_UPS_CHECKED);
    let asked_about: Vec<&Finding> = to_check.iter().chain(&to_follow).copied().collect();
    let mut checks: HashMap<String, Check> = HashMap::new();
    let mut checker = None;
    let mut stage_check_exec: Option<StageExecution> = None;
    let mut stage_harm_exec: Option<StageExecution> = None;
    let mut check_duration_ms = 0u64;
    let mut check_batches = 0usize;
    let mut check_batch_failures = 0usize;
    let mut final_check_batch_failures = 0usize;
    let mut reading_duration_ms = 0u64;
    let mut reading_checked_count = 0usize;
    let mut reading_answered_count = 0usize;
    let mut reading_batch_failures = 0usize;
    let mut harm_duration_ms = 0u64;
    let mut harm_inputs: Vec<(String, usize)> = Vec::new();
    let mut harm_answered_keys: HashSet<String> = HashSet::new();
    let mut harm_failed_batches: Vec<usize> = Vec::new();
    if !asked_about.is_empty() {
        check_cancelled()?;
        let mut agent = checker_agent;
        let verifying = |who: &str| {
            format!(
                "{who} verifying {} candidate {}",
                asked_about.len(),
                if asked_about.len() == 1 { "finding" } else { "findings" }
            )
        };
        let batches: Vec<&[&Finding]> =
            to_check.chunks(CHECK_BATCH).chain(to_follow.chunks(CHECK_BATCH)).collect();

        // Preflight local oMLX when enabled (unless already preflighted for
        // standing checks); if unreachable or the configured model cannot be
        // served, fall back cleanly to paid frontier models with an explicit
        // note in `review.notes`.
        if effective_backend == ChangeReviewBackend::LocalOmlx && !local_preflight_done {
            match preflight_local_omlx(context, paths, migrated_entry.as_ref()) {
                Ok(client) => local_client = Some(client),
                Err(err) => {
                    notes.push(format!(
                        "Local oMLX ({} at {}) was unavailable ({}); fell back to paid frontier models for Stage::Check and Stage::Harm.",
                        err.model, err.endpoint, err.reason,
                    ));
                    local_fallback_reason = Some(err.reason);
                }
            }
        }

        let paid_prompts = || -> Vec<String> {
            batches
                .iter()
                .map(|batch| prompt::check_prompt(&scope, fix, request.request, batch))
                .collect()
        };

        let check_label = match &local_client {
            Some(client) => format!("oMLX ({})", client.model()),
            None => agent.display_name().to_owned(),
        };
        update_tracker(&|p| {
            p.stage = progress::ReviewStage::Checking;
            p.findings_so_far = asked_about.len();
            p.check_total = batches.len();
            p.check_completed = 0;
            p.detail = Some(verifying(&check_label));
        });
        report_stage(&format!(
            "Verifying {} candidate {}",
            asked_about.len(),
            if asked_about.len() == 1 { "finding" } else { "findings" }
        ));
        check_batches = batches.len();
        let check_started = Instant::now();
        let bump_check = || {
            if let Some(t) = &tracker {
                t.update(|p| p.check_completed += 1);
            }
        };

        let mut used_local_check = false;
        let mut check_partial_fallback_reason: Option<String> = None;
        let mut check_paid_retry_batches: HashSet<usize> = HashSet::new();
        let mut answers: Vec<Result<HashMap<String, Check>, String>> = Vec::new();
        if let Some(client) = local_client.as_ref() {
            // Sequential execution (concurrency = 1) to avoid unified-memory
            // contention and maximize Splash KV cache reuse.
            let mut local_answers = Vec::with_capacity(batches.len());
            let reviewed_tree_ref = fix.and_then(|f| f.since.as_deref());
            let tools_res = local_omlx::LocalSnapshotTools::new(
                &scope.worktree,
                &scope.base,
                reviewed_tree_ref,
                &git,
            );
            for batch in &batches {
                check_cancelled()?;
                let res = match &tools_res {
                    Ok(tools_exec) => {
                        let expected_keys: Vec<String> =
                            batch.iter().map(|f| f.id.clone()).collect();
                        let context_bundle = prompt::local_check_context_bundle(
                            &scope,
                            fix,
                            &git,
                            |rel| tools_exec.is_clean_filtered(rel),
                            |rel, start, end| {
                                tools_exec
                                    .read_file(
                                        local_omlx::SnapshotSide::Head,
                                        rel,
                                        start,
                                        Some(end),
                                    )
                                    .ok()
                            },
                            batch,
                        );
                        let initial_prompt = prompt::local_route_check_prompt(
                            &scope,
                            fix,
                            request.request,
                            batch,
                            &context_bundle,
                        );
                        client
                            .run_check_batch(
                                tools_exec,
                                &initial_prompt,
                                &expected_keys,
                                fix.is_some(),
                                request.cancel,
                            )
                            .map(|map| {
                                map.into_iter()
                                    .map(|(k, ans)| (k, check_from_local_answer(ans)))
                                    .collect()
                            })
                    }
                    Err(err) => Err(err.clone()),
                };
                check_cancelled()?;
                bump_check();
                local_answers.push(res);
            }
            let failed_indices: Vec<usize> = local_answers
                .iter()
                .enumerate()
                .filter_map(|(idx, r)| r.is_err().then_some(idx))
                .collect();
            if failed_indices.len() == local_answers.len() {
                check_cancelled()?;
                let first_err = local_answers
                    .iter()
                    .find_map(|r| r.as_ref().err())
                    .cloned()
                    .unwrap_or_else(|| "unknown error".to_owned());
                notes.push(format!(
                    "Local oMLX ({} at {}) failed during Stage::Check ({first_err}); fell back to paid frontier models for Stage::Check and Stage::Harm.",
                    client.model(),
                    client.endpoint(),
                ));
                local_fallback_reason = Some(first_err);
                local_client = None;
                check_batches += batches.len();
                check_batch_failures += local_answers.len();
                update_tracker(&|p| {
                    p.check_total = batches.len();
                    p.check_completed = 0;
                    p.detail = Some(verifying(agent.display_name()));
                });
            } else {
                if !failed_indices.is_empty() {
                    check_cancelled()?;
                    let first_err = failed_indices
                        .iter()
                        .find_map(|&idx| local_answers[idx].as_ref().err())
                        .cloned()
                        .unwrap_or_else(|| "unknown error".to_owned());
                    let retry_prompts: Vec<String> = failed_indices
                        .iter()
                        .map(|&idx| {
                            prompt::check_prompt(&scope, fix, request.request, batches[idx])
                        })
                        .collect();
                    let retry_detail = |who: &str| {
                        format!(
                            "{who} retrying {} failed verification {}",
                            retry_prompts.len(),
                            if retry_prompts.len() == 1 { "batch" } else { "batches" }
                        )
                    };
                    update_tracker(&|p| {
                        p.check_total = retry_prompts.len();
                        p.check_completed = 0;
                        p.detail = Some(retry_detail(agent.display_name()));
                    });
                    check_batches += retry_prompts.len();
                    check_batch_failures += failed_indices.len();
                    let mut retried = ask_checker(
                        context,
                        agent,
                        settings::Stage::Check,
                        worktree,
                        &retry_prompts,
                        parse_checks,
                        &bump_check,
                    );
                    if let Some(other) = stand_in
                        && !agents.contains(&agent)
                        && retried.iter().all(Result::is_err)
                    {
                        check_cancelled()?;
                        other_checker_because = Some(checked_instead(other, agent, false));
                        (agent, checker_agent) = (other, other);
                        update_tracker(&|p| {
                            p.check_total = retry_prompts.len();
                            p.check_completed = 0;
                            p.detail = Some(retry_detail(agent.display_name()));
                        });
                        check_batches += retry_prompts.len();
                        check_batch_failures += retried.len();
                        retried = ask_checker(
                            context,
                            agent,
                            settings::Stage::Check,
                            worktree,
                            &retry_prompts,
                            parse_checks,
                            &bump_check,
                        );
                    }
                    for (&idx, res) in failed_indices.iter().zip(retried) {
                        check_paid_retry_batches.insert(idx);
                        local_answers[idx] = res;
                    }
                    notes.push(format!(
                        "Local oMLX ({} at {}) failed on {} of {} Stage::Check batch(es) ({first_err}); retried those batch(es) on paid frontier model ({}).",
                        client.model(),
                        client.endpoint(),
                        failed_indices.len(),
                        local_answers.len(),
                        agent.display_name(),
                    ));
                    check_partial_fallback_reason = Some(format!(
                        "{} of {} batches retried on paid ({}): {first_err}",
                        failed_indices.len(),
                        local_answers.len(),
                        agent.display_name(),
                    ));
                }
                used_local_check = true;
                answers = local_answers;
            }
        }

        if !used_local_check {
            check_cancelled()?;
            let prompts = paid_prompts();
            let ask = |agent| {
                let stage = settings::Stage::Check;
                ask_checker(context, agent, stage, worktree, &prompts, parse_checks, &bump_check)
            };
            answers = ask(agent);
            // A checker that did not review (only another agent was named) may
            // turn out only here not to be signed in.
            if let Some(other) = stand_in
                && !agents.contains(&agent)
                && answers.iter().all(Result::is_err)
            {
                check_cancelled()?;
                other_checker_because = Some(checked_instead(other, agent, false));
                (agent, checker_agent) = (other, other);
                update_tracker(&|p| {
                    p.check_completed = 0;
                    p.detail = Some(verifying(agent.display_name()));
                });
                // Both attempts count: the time taken is that of both.
                check_batches += prompts.len();
                check_batch_failures += answers.len();
                answers = ask(agent);
            }
        }
        check_duration_ms = check_started.elapsed().as_millis() as u64;
        final_check_batch_failures = answers.iter().filter(|a| a.is_err()).count();
        check_batch_failures += final_check_batch_failures;

        if used_local_check {
            if let Some(client) = local_client.as_ref() {
                stage_check_exec = Some(StageExecution {
                    backend: "local_omlx".to_owned(),
                    provider: "oMLX".to_owned(),
                    model: Some(client.model().to_owned()),
                    effort: Some(local_omlx::CHECK_REASONING_EFFORT.to_owned()),
                    endpoint: Some(client.endpoint().to_owned()),
                    fallback_reason: check_partial_fallback_reason,
                });
            }
        } else {
            let run_settings = settings::for_agent(agent, settings::Stage::Check);
            stage_check_exec = Some(StageExecution {
                backend: "paid".to_owned(),
                provider: agent.display_name().to_owned(),
                model: run_settings.model,
                effort: run_settings.effort,
                endpoint: None,
                fallback_reason: local_fallback_reason.clone(),
            });
        }
        // What may be a follow-up is offered only once checked: say so when
        // that check did not finish, rather than let the report look complete.
        if answers.iter().skip(to_check.chunks(CHECK_BATCH).len()).any(|a| a.is_err()) {
            notes.push(
                "Some findings withheld as older than this change or outside it were not checked, because that step did not finish, so they are not offered as follow-ups. Review again to have them checked."
                    .to_owned(),
            );
        }
        let answered =
            batches.iter().enumerate().zip(answers).flat_map(|((batch_idx, batch), answers)| {
                answers.into_iter().flatten().map(move |answer| (batch_idx, *batch, answer))
            });
        let mut local_check_contributed = false;
        let mut paid_retry_check_contributed = false;
        for (batch_idx, batch, (id, mut check)) in answered {
            // An answer about a finding another run was asked about is a
            // slip, and must not replace that run's.
            let Some(finding) = batch.iter().find(|f| f.id == id) else { continue };
            if used_local_check {
                if check_paid_retry_batches.contains(&batch_idx) {
                    paid_retry_check_contributed = true;
                } else {
                    local_check_contributed = true;
                }
            }
            let is_arch = finding.architecture;
            if check.intent != Intent::None {
                let (found, provenance) = if is_arch {
                    let found = architecture::verified(
                        worktree,
                        &check.source,
                        &check.quote,
                        request.request,
                    );
                    let provenance = sources.provenance_for_verified(
                        Some(&git),
                        &check.source,
                        &check.quote,
                        request.request,
                        found,
                    );
                    (found, provenance)
                } else {
                    sources.verify_citation(
                        Some(&git),
                        &check.source,
                        &check.quote,
                        request.request,
                    )
                };
                check.quote_found = found;
                check.quote_provenance = Some(provenance);
            } else {
                check.quote_found = false;
                check.quote_provenance = None;
            }
            if is_arch {
                architecture::pin(&mut check);
            }
            // The checker's word that a problem is older than the edit
            // counts only with the reviewed code that shows it.
            check.reviewed_found = check.since_review == Since::ThereBefore
                && !is_arch
                && fix.is_some_and(|fix| {
                    rereview::was_reviewed(fix, &git, &check.reviewed_source, &check.reviewed_quote)
                });
            if fix.is_none() {
                check.since_review = Since::Unasked;
            }
            // Only the later questions may say how the request reads, or
            // how bad it would be to leave.
            check.reading = Reading::One;
            check.passage.clear();
            check.passage_source.clear();
            check.passage_found = false;
            check.passage_provenance = None;
            check.other_reading.clear();
            check.harm = Harm::Unrated;
            check.harm_why.clear();
            checks.insert(id, check);
        }
        if !checks.is_empty() {
            checker = Some(if used_local_check {
                let local_label = local_client
                    .as_ref()
                    .map(|c| format!("oMLX ({})", c.model()))
                    .unwrap_or_else(|| "oMLX".to_owned());
                match (local_check_contributed, paid_retry_check_contributed) {
                    (true, true) => format!("{local_label} + {}", agent.display_name()),
                    (false, true) => agent.display_name().to_owned(),
                    _ => local_label,
                }
            } else {
                agent.display_name().to_owned()
            });
        }

        // What would be fixed is asked one thing more: whether it is a
        // defect only under one reading of what was asked for.
        // Always runs on paid frontier models (Stage::Reading).
        let to_read: Vec<&Finding> = to_check
            .iter()
            .copied()
            .filter(|finding| checks.get(&finding.id).is_some_and(decide::would_be_fixed))
            .collect();
        reading_checked_count = to_read.len();
        let prompts: Vec<String> = to_read
            .chunks(CHECK_BATCH)
            .map(|batch| prompt::reading_prompt(&scope, request.request, batch))
            .collect();
        check_cancelled()?;
        if !prompts.is_empty() {
            update_tracker(&|p| {
                p.stage = progress::ReviewStage::CheckingReading;
                p.check_total = prompts.len();
                p.check_completed = 0;
                p.detail = Some(format!(
                    "Checking {} {} against request readings",
                    to_read.len(),
                    if to_read.len() == 1 { "finding" } else { "findings" }
                ));
            });
            report_stage("Checking findings against PR intent");
        }
        let reading_started = Instant::now();
        let mut answers = ask_checker(
            context,
            agent,
            settings::Stage::Reading,
            worktree,
            &prompts,
            parse_readings,
            &bump_check,
        );
        if used_local_check
            && !prompts.is_empty()
            && let Some(other) = stand_in
            && !agents.contains(&agent)
            && answers.iter().all(Result::is_err)
        {
            check_cancelled()?;
            (agent, checker_agent) = (other, other);
            update_tracker(&|p| {
                p.check_completed = 0;
            });
            answers = ask_checker(
                context,
                agent,
                settings::Stage::Reading,
                worktree,
                &prompts,
                parse_readings,
                &bump_check,
            );
        }
        if !prompts.is_empty() {
            reading_duration_ms = reading_started.elapsed().as_millis() as u64;
        }
        let unread = answers.iter().filter(|answer| answer.is_err()).count();
        reading_batch_failures = unread;
        let answered = to_read.chunks(CHECK_BATCH).zip(answers).flat_map(|(batch, answers)| {
            answers.into_iter().flatten().map(move |answer| (batch, answer))
        });
        let mut reading_answered_ids: HashSet<String> = HashSet::new();
        for (batch, answer) in answered {
            // Only about a finding that run was asked about: another run's
            // must not replace that run's answer.
            let Some(finding) = batch.iter().find(|f| f.id.eq_ignore_ascii_case(answer.key.trim()))
            else {
                continue;
            };
            let Some(check) = checks.get_mut(&finding.id) else {
                continue;
            };
            reading_answered_ids.insert(finding.id.clone());
            check.reading = answer.reading;
            if answer.reading == Reading::Open {
                let is_arch = finding.architecture;
                let (found, provenance) = if is_arch {
                    let found = architecture::verified(
                        worktree,
                        &answer.source,
                        &answer.quote,
                        request.request,
                    );
                    let provenance = sources.provenance_for_verified(
                        Some(&git),
                        &answer.source,
                        &answer.quote,
                        request.request,
                        found,
                    );
                    (found, provenance)
                } else {
                    sources.verify_citation(
                        Some(&git),
                        &answer.source,
                        &answer.quote,
                        request.request,
                    )
                };
                check.passage_found = found;
                check.passage_provenance = Some(provenance);
                if is_arch {
                    architecture::pin(check);
                }
                check.passage = answer.quote;
                check.passage_source = answer.source;
                check.other_reading = answer.other_reading;
            } else {
                check.passage.clear();
                check.passage_source.clear();
                check.passage_found = false;
                check.passage_provenance = None;
                check.other_reading.clear();
            }
        }
        reading_answered_count = reading_answered_ids.len();
        if unread > 0 {
            notes.push(
                "Some findings under Fix were not checked for resting on one reading of the request, because that step did not finish. If a fix seems to go beyond what was asked for, ask before making it."
                    .to_owned(),
            );
        }

        // What is headed for Ask first or Follow-ups is put in order of what leaving it
        // would cost, so that the list's serious few are not buried. If
        // this fails the list is only in its usual order.
        let to_weigh: Vec<(&Finding, &str)> = asked_about
            .iter()
            .filter_map(|finding| {
                let check = checks
                    .get(&finding.id)
                    .filter(|check| decide::would_be_weighed(finding, check))?;
                Some((*finding, check.why.as_str()))
            })
            .collect();
        let weigh_chunks: Vec<&[(&Finding, &str)]> = to_weigh.chunks(CHECK_BATCH).collect();
        let weigh_batches: Vec<Vec<String>> = weigh_chunks
            .iter()
            .map(|batch| batch.iter().map(|(finding, _)| finding.id.clone()).collect())
            .collect();
        harm_inputs = to_weigh
            .iter()
            .enumerate()
            .map(|(index, (finding, _))| (finding.id.clone(), index / CHECK_BATCH))
            .collect();
        check_cancelled()?;
        if !weigh_chunks.is_empty() {
            update_tracker(&|p| {
                p.stage = progress::ReviewStage::WeighingHarm;
                p.check_total = weigh_chunks.len();
                p.check_completed = 0;
                p.detail = Some(format!(
                    "Ordering {} {} for you to decide",
                    to_weigh.len(),
                    if to_weigh.len() == 1 { "finding" } else { "findings" }
                ));
            });
            report_stage("Ordering findings");
        }
        let harm_started = Instant::now();
        let mut used_local_harm = false;
        let mut harm_fallback_reason = local_fallback_reason.clone();
        let mut harm_partial_fallback_reason: Option<String> = None;
        let mut answers: Vec<Result<Vec<HarmAnswer>, String>> = Vec::new();
        if !weigh_chunks.is_empty() {
            if let Some(client) = local_client.as_ref() {
                // Sequential execution (concurrency = 1).
                let mut local_answers = Vec::with_capacity(weigh_chunks.len());
                for batch in &weigh_chunks {
                    check_cancelled()?;
                    let expected_keys: Vec<String> =
                        batch.iter().map(|(f, _)| f.id.clone()).collect();
                    let prompt_text = prompt::harm_prompt(&scope, batch);
                    let res = client
                        .run_harm_batch(&prompt_text, &expected_keys, request.cancel)
                        .map(|items| {
                            items
                                .into_iter()
                                .map(|item| HarmAnswer {
                                    key: item.key,
                                    harm: match item.harm.as_str() {
                                        "serious" => Harm::Serious,
                                        "limited" => Harm::Limited,
                                        _ => Harm::Unrated,
                                    },
                                    because: item.because,
                                })
                                .collect()
                        });
                    check_cancelled()?;
                    bump_check();
                    local_answers.push(res);
                }
                let failed_indices: Vec<usize> = local_answers
                    .iter()
                    .enumerate()
                    .filter_map(|(idx, r)| r.is_err().then_some(idx))
                    .collect();
                if failed_indices.len() == local_answers.len() {
                    check_cancelled()?;
                    let first_err = local_answers
                        .iter()
                        .find_map(|r| r.as_ref().err())
                        .cloned()
                        .unwrap_or_else(|| "unknown error".to_owned());
                    notes.push(format!(
                        "Local oMLX ({} at {}) failed during Stage::Harm ({first_err}); fell back to paid frontier model for Stage::Harm.",
                        client.model(),
                        client.endpoint(),
                    ));
                    harm_fallback_reason = Some(first_err);
                    update_tracker(&|p| {
                        p.check_total = weigh_chunks.len();
                        p.check_completed = 0;
                    });
                } else {
                    if !failed_indices.is_empty() {
                        check_cancelled()?;
                        let first_err = failed_indices
                            .iter()
                            .find_map(|&idx| local_answers[idx].as_ref().err())
                            .cloned()
                            .unwrap_or_else(|| "unknown error".to_owned());
                        let retry_prompts: Vec<String> = failed_indices
                            .iter()
                            .map(|&idx| prompt::harm_prompt(&scope, weigh_chunks[idx]))
                            .collect();
                        update_tracker(&|p| {
                            p.check_total = retry_prompts.len();
                            p.check_completed = 0;
                            p.detail = Some(format!(
                                "{} retrying {} failed ordering {}",
                                agent.display_name(),
                                retry_prompts.len(),
                                if retry_prompts.len() == 1 { "batch" } else { "batches" }
                            ));
                        });
                        let retried = ask_checker(
                            context,
                            agent,
                            settings::Stage::Harm,
                            worktree,
                            &retry_prompts,
                            parse_harms,
                            &bump_check,
                        );
                        for (&idx, res) in failed_indices.iter().zip(retried) {
                            local_answers[idx] = res;
                        }
                        notes.push(format!(
                            "Local oMLX ({} at {}) failed on {} of {} Stage::Harm batch(es) ({first_err}); retried those batch(es) on paid frontier model ({}).",
                            client.model(),
                            client.endpoint(),
                            failed_indices.len(),
                            local_answers.len(),
                            agent.display_name(),
                        ));
                        harm_partial_fallback_reason = Some(format!(
                            "{} of {} batches retried on paid ({}): {first_err}",
                            failed_indices.len(),
                            local_answers.len(),
                            agent.display_name(),
                        ));
                    }
                    used_local_harm = true;
                    answers = local_answers;
                }
            }
            if !used_local_harm {
                check_cancelled()?;
                let prompts: Vec<String> =
                    weigh_chunks.iter().map(|batch| prompt::harm_prompt(&scope, batch)).collect();
                answers = ask_checker(
                    context,
                    agent,
                    settings::Stage::Harm,
                    worktree,
                    &prompts,
                    parse_harms,
                    &bump_check,
                );
            }
            harm_duration_ms = harm_started.elapsed().as_millis() as u64;
            if used_local_harm {
                if let Some(client) = local_client.as_ref() {
                    stage_harm_exec = Some(StageExecution {
                        backend: "local_omlx".to_owned(),
                        provider: "oMLX".to_owned(),
                        model: Some(client.model().to_owned()),
                        effort: Some(local_omlx::HARM_REASONING_EFFORT.to_owned()),
                        endpoint: Some(client.endpoint().to_owned()),
                        fallback_reason: harm_partial_fallback_reason,
                    });
                }
            } else {
                let run_settings = settings::for_agent(agent, settings::Stage::Harm);
                stage_harm_exec = Some(StageExecution {
                    backend: "paid".to_owned(),
                    provider: agent.display_name().to_owned(),
                    model: run_settings.model,
                    effort: run_settings.effort,
                    endpoint: None,
                    fallback_reason: harm_fallback_reason,
                });
            }
        }
        for (batch_idx, (batch, batch_result)) in weigh_batches.iter().zip(answers).enumerate() {
            match batch_result {
                Ok(batch_answers) => {
                    for answer in batch_answers {
                        let Some(finding_id) =
                            batch.iter().find(|id| id.eq_ignore_ascii_case(answer.key.trim()))
                        else {
                            continue;
                        };
                        if let Some(check) = checks.get_mut(finding_id) {
                            harm_answered_keys.insert(finding_id.trim().to_uppercase());
                            check.harm = answer.harm;
                            check.harm_why = decide::standalone_harm_why(&answer.because);
                        }
                    }
                }
                Err(_) => harm_failed_batches.push(batch_idx),
            }
        }
    }
    let asked_about_count = asked_about.len();
    let checked_count = checks.len();
    let mut tracked_ids: Vec<Option<String>> =
        findings.iter().map(|finding| Some(finding.id.clone())).collect();
    let unchecked = decide::settle_tracking(&mut findings, &mut tracked_ids, checks, &decided);
    // What the earlier review found joins what this one did.
    let round = match (&earlier, owed) {
        (Some(earlier), Some(owed)) => {
            if standings_answered && checker.is_none() {
                checker = standings_checker_label;
            }
            rereview::carry_architecture(&earlier.report, &mut findings);
            findings.extend(owed.asked);
            findings.extend(owed.kept);
            tracked_ids.resize(findings.len(), None);
            decide::in_order_tracking(&mut findings, &mut tracked_ids);
            let previous = &earlier.report.id;
            notes.push(if idle {
                format!(
                    "Nothing has been edited since review {previous}, so nothing was reviewed again: what it found is carried forward as it was. `tempest review --full` reviews the whole change again."
                )
            } else {
                format!(
                    "This is a re-review: only what was edited since review {previous} was looked at for new findings, and that review's findings were checked again where the edit touched their file. `tempest review --full` reviews the whole change again."
                )
            });
            rereview::round(earlier, &findings)
        }
        _ => Round {
            number: 1,
            full_because,
            new_findings: findings
                .iter()
                .filter(|finding| matches!(finding.tier, Tier::Fix | Tier::Ask))
                .count(),
            ..Default::default()
        },
    };
    if checker.as_deref() == Some(checker_agent.display_name()) {
        notes.extend(other_checker_because);
    }
    if idle {
        runs.clear();
        reviewer_stats.clear();
    }
    if unchecked > 0 {
        notes.push(format!(
            "{} under Fix {} not checked against the code, because that step did not finish for {}. Check that each is right, comes from this change and is not something done on purpose before fixing it.",
            if unchecked == 1 { "One finding".to_owned() } else { format!("{unchecked} findings") },
            if unchecked == 1 { "was" } else { "were" },
            if unchecked == 1 { "it" } else { "them" },
        ));
    }

    if !scope.untracked.is_empty() {
        let shown: Vec<&str> = scope.untracked.iter().take(5).map(String::as_str).collect();
        let more = scope.untracked.len().saturating_sub(shown.len());
        notes.push(format!(
            "Not reviewed, because git does not track {} yet: {}{}. Add them (`git add`) and review again if they are part of the change.",
            if scope.untracked.len() == 1 { "it" } else { "them" },
            shown.join(", "),
            if more > 0 { format!(" and {more} more") } else { String::new() },
        ));
    }

    check_cancelled()?;
    update_tracker(&|p| {
        p.stage = progress::ReviewStage::Saving;
        p.detail = Some("Saving review report and file snapshots".to_owned());
    });

    let saved_request = request
        .request
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| text.chars().take(prompt::MAX_REQUEST_CHARS).collect::<String>());

    let pre_to_final: HashMap<String, String> = findings
        .iter()
        .zip(tracked_ids)
        .filter_map(|(finding, pre_id)| Some((pre_id?, finding.id.clone())))
        .collect();
    let harm_stage = Some(HarmStageRecord {
        inputs: harm_inputs
            .into_iter()
            .map(|(input_key, batch)| {
                let finding_id = pre_to_final.get(&input_key).cloned().unwrap_or_default();
                let answered = harm_answered_keys.contains(&input_key.trim().to_uppercase());
                HarmInputRecord { input_key, finding_id, batch, answered }
            })
            .collect(),
        batch_size: Some(CHECK_BATCH),
        failed_batches: harm_failed_batches,
    });

    let stages =
        (stage_standing_exec.is_some() || stage_check_exec.is_some() || stage_harm_exec.is_some())
            .then_some(StageProvenance {
                standing: stage_standing_exec,
                check: stage_check_exec,
                harm: stage_harm_exec,
            });

    let report = ReviewReport {
        schema_version: REPORT_SCHEMA_VERSION,
        id: review_id,
        worktree: worktree.to_string_lossy().into_owned(),
        repository: Some(follow_ups::repository_of(worktree)),
        base_name: scope.base_name.clone(),
        base: scope.base.clone(),
        head: scope.head.clone(),
        created_at_ms: crate::time::now_ms(),
        files_changed: scope.files.len(),
        additions: scope.additions(),
        deletions: scope.deletions(),
        reviewers: runs,
        focused,
        checker,
        stages,
        request: saved_request,
        invoked_by: invoked_by.map(str::to_owned),
        reviewed_tree,
        round: Some(round),
        harm_stage,
        findings,
        notes,
    };

    let eval_capture_payload = if let Some(capture_cfg) = &request.eval_capture {
        if earlier.is_some() {
            return Err("evaluation pair capture is not allowed during re-reviews".to_owned());
        }
        let tier_str = |tier: Tier| match tier {
            Tier::Fix => "fix",
            Tier::Ask => "ask",
            Tier::FollowUp => "follow_up",
            Tier::Withheld => "withheld",
        };
        let severity_str = |severity: Severity| match severity {
            Severity::Nit => "nit",
            Severity::Minor => "minor",
            Severity::Major => "major",
            Severity::Blocker => "blocker",
        };
        let side_from = |item: &Assessed, slot: usize| eval_capture::CapturedPairSide {
            reviewer: item.reviewer,
            agent: names.get(item.reviewer).cloned().unwrap_or_default(),
            slot,
            grounded: item.grounded,
            shown: item.withheld.is_none(),
            severity: severity_str(item.severity).to_owned(),
            focused: item.raw.focused,
            file: item.file.clone().unwrap_or_else(|| item.raw.file.trim().to_owned()),
            line: item.raw.line,
            title: item.raw.title.trim().to_owned(),
            failure_scenario: item.raw.failure_scenario.trim().to_owned(),
        };
        let final_by_id: HashMap<&str, Tier> =
            report.findings.iter().map(|f| (f.id.as_str(), f.tier)).collect();
        let accepted_pairs = accepted_pair_tracks
            .into_iter()
            .filter_map(|track| {
                let left = assessed[0].get(track.slot_a)?;
                let right = assessed[1].get(track.slot_b)?;
                let finding_id = pre_to_final.get(&track.pre_sort_id)?.clone();
                let final_tier = tier_str(*final_by_id.get(finding_id.as_str())?).to_owned();
                Some(eval_capture::CapturedPair {
                    slot_a: track.slot_a,
                    slot_b: track.slot_b,
                    lead_reviewer: track.lead_reviewer,
                    lead_agent: names.get(track.lead_reviewer).cloned().unwrap_or_default(),
                    pre_sort_id: track.pre_sort_id,
                    finding_id,
                    final_tier,
                    side_a: side_from(left, track.slot_a),
                    side_b: side_from(right, track.slot_b),
                })
            })
            .collect();
        let capture = eval_capture::EvalPairCapture {
            schema_version: eval_capture::PAIR_CAPTURE_SCHEMA_VERSION,
            case_id: capture_cfg.case_id.clone(),
            repeat: capture_cfg.repeat,
            split: capture_cfg.split.clone(),
            report_id: report.id.clone(),
            base: report.base.clone(),
            head: report.head.clone(),
            reviewers: [names[0].clone(), names[1].clone()],
            pairing_mode: pairing_mode.to_owned(),
            reviewer_finding_counts: [assessed[0].len(), assessed[1].len()],
            accepted_pairs,
        };
        let (file_name, bytes) =
            capture_cfg.serialize_capture(paths.root(), &scope.worktree, request.full, &capture)?;
        Some((capture_cfg, capture, file_name, bytes))
    } else {
        None
    };

    if let Some(review_snapshot) = &mut review_snapshot {
        snapshot::augment_snapshot_for_findings(worktree, &report.findings, review_snapshot);
        if let Some((_, capture, _, _)) = &eval_capture_payload {
            snapshot::augment_snapshot_for_eval_capture_with_git(
                &scope.worktree,
                &git,
                report.reviewed_tree.as_deref(),
                capture,
                review_snapshot,
            )?;
            snapshot::save_snapshot(paths, review_snapshot)?;
        } else {
            let _ = snapshot::save_snapshot(paths, review_snapshot);
        }
    }

    if !request.skip_report_save {
        save_report(paths, &report)?;
    }

    if let Some((capture_cfg, _, file_name, bytes)) = eval_capture_payload {
        write_atomic_private_under(
            &capture_cfg.eval_dir,
            &[eval_capture::CAPTURES_SUBDIR],
            &file_name,
            &bytes,
        )
        .map_err(|error| format!("failed to write evaluation pair capture: {}", error.kind()))?;
    }

    if telemetry_enabled {
        let mut withheld_by_reason = BTreeMap::new();
        for (reason, count) in report.withheld_counts() {
            let key = serde_json::to_value(reason)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_else(|| reason.label().to_owned());
            withheld_by_reason.insert(key, count);
        }
        let mut severity_shown = BTreeMap::new();
        let mut consequence_shown = BTreeMap::new();
        let mut fix_count = 0usize;
        let mut ask_count = 0usize;
        let mut withheld_count = 0usize;
        let mut fix_corroborated = 0usize;
        let mut ask_corroborated = 0usize;
        let mut reading_open_count = 0usize;
        let mut harm_serious_count = 0usize;
        let mut harm_limited_count = 0usize;
        let mut harm_unrated_count = 0usize;
        let mut quote_total = 0usize;
        let mut quote_found_count = 0usize;
        let mut passage_total = 0usize;
        let mut passage_found_count = 0usize;
        let mut ask_stated_intent = 0usize;
        let mut ask_open_reading = 0usize;
        let mut ask_new_path = 0usize;
        let mut security_shown = 0usize;
        let mut grounded_shown = 0usize;
        let mut ungrounded_shown = 0usize;
        let mut focused_fix = 0usize;
        let mut focused_ask = 0usize;
        let mut focused_withheld = 0usize;

        for finding in &report.findings {
            match finding.tier {
                Tier::Fix => {
                    fix_count += 1;
                    if finding.corroborated {
                        fix_corroborated += 1;
                    }
                    if finding.focused {
                        focused_fix += 1;
                    }
                }
                Tier::Ask => {
                    ask_count += 1;
                    if finding.corroborated {
                        ask_corroborated += 1;
                    }
                    if finding.focused {
                        focused_ask += 1;
                    }
                    if let Some(check) = &finding.check {
                        if check.intent == Intent::Stated {
                            ask_stated_intent += 1;
                        } else if check.cause == Cause::NewPath {
                            ask_new_path += 1;
                        } else if check.reading == Reading::Open {
                            ask_open_reading += 1;
                        }
                        match check.harm {
                            Harm::Serious => harm_serious_count += 1,
                            Harm::Limited => harm_limited_count += 1,
                            Harm::Unrated => harm_unrated_count += 1,
                        }
                    }
                }
                // Counted with what is withheld, as these were before they
                // were offered: neither is the change's to fix.
                Tier::FollowUp | Tier::Withheld => {
                    withheld_count += 1;
                    if finding.focused {
                        focused_withheld += 1;
                    }
                }
            }
            if let Some(check) = &finding.check {
                if check.intent != Intent::None {
                    quote_total += 1;
                    if check.quote_found {
                        quote_found_count += 1;
                    }
                }
                if check.reading == Reading::Open {
                    reading_open_count += 1;
                    passage_total += 1;
                    if check.passage_found {
                        passage_found_count += 1;
                    }
                }
            }
            if matches!(finding.tier, Tier::Fix | Tier::Ask) {
                *severity_shown.entry(finding.severity.as_str().to_owned()).or_default() += 1;
                *consequence_shown.entry(finding.consequence.as_str().to_owned()).or_default() += 1;
                if finding.security {
                    security_shown += 1;
                }
                if finding.grounded {
                    grounded_shown += 1;
                } else {
                    ungrounded_shown += 1;
                }
            }
        }

        let focused_stat = report.focused.as_ref().map(|run| FocusedPassStat {
            agent: run.agent.clone(),
            reported: run.reported,
            duration_ms: focused_duration_ms,
            succeeded: run.error.is_none(),
            error_kind: run.error.as_deref().map(review_stats::classify_error),
            reaching_fix: focused_fix,
            reaching_ask: focused_ask,
            withheld: focused_withheld,
        });

        let event =
            ReviewTelemetryEvent::ChangeReviewCompleted(Box::new(ChangeReviewCompletedEvent {
                review_id: report.id.clone(),
                worktree: report.worktree.clone(),
                base: report.base.clone(),
                head: report.head.clone(),
                source: request.source,
                has_request,
                request_truncated,
                files_changed: report.files_changed,
                additions: report.additions,
                deletions: report.deletions,
                untracked_files: scope.untracked.len(),
                total_duration_ms: started.elapsed().as_millis() as u64,
                reviewers_duration_ms,
                pairing_duration_ms,
                check_duration_ms,
                reading_duration_ms,
                harm_duration_ms,
                reviewers: reviewer_stats,
                focused: focused_stat,
                pairing_mode: pairing_mode.to_owned(),
                pairs_found,
                checker_agent: report.checker.clone(),
                fix_count,
                ask_count,
                withheld_count,
                fix_corroborated,
                ask_corroborated,
                fix_unchecked: unchecked,
                checked_count,
                check_batches,
                check_batch_failures,
                reading_checked_count,
                reading_open_count,
                reading_batch_failures,
                harm_serious_count,
                harm_limited_count,
                harm_unrated_count,
                quote_total,
                quote_found_count,
                passage_total,
                passage_found_count,
                ask_stated_intent,
                ask_open_reading,
                ask_new_path,
                withheld_by_reason,
                severity_shown,
                consequence_shown,
                security_shown,
                grounded_shown,
                ungrounded_shown,
                ts_ms: report.created_at_ms,
            }));
        let _ = review_stats::append_telemetry(paths, &event);
    }

    // Opt-in shadow second opinion: runs after normal settlement and saving on
    // complete first reviews only (excluding re-reviews, `--full` / fallback
    // re-runs of an already-reviewed change on the same base, and partial
    // check/reading runs), taking `&report` immutably so it can never alter
    // visible reports, ordering, saved decisions or agent instructions.
    let is_complete_first_review = earlier.is_none()
        && !had_prior_review_for_base
        && !report.reviewers.iter().any(|run| run.error.is_some())
        && !report.focused.as_ref().is_some_and(|run| run.error.is_some())
        && pairing_mode != "text_fallback_error"
        && final_check_batch_failures == 0
        && checked_count == asked_about_count
        && unchecked == 0
        && reading_batch_failures == 0
        && reading_answered_count == reading_checked_count;
    if context.config.change_review_second_opinion_enabled() && is_complete_first_review {
        run_second_opinion_shadow(context, paths, &scope, &git, request.request, &report);
    }

    drop(tracker);
    Ok(report)
}

/// Eligibility rule matching `tools/screen.py` (`route`): focused Follow-up in
/// a newly added tracked file (with rename detection), `holds=yes`,
/// `cause=before`, and `intent!=stated`, excluding carried findings and
/// architecture checks. Must run after `decide::settle`, which moves prior
/// owner decisions to `Tier::Withheld` (`AlreadyDecided`).
pub fn second_opinion_is_eligible(finding: &Finding, added_files: &HashSet<&str>) -> bool {
    if finding.architecture || finding.carried.is_some() {
        return false;
    }
    if finding.tier != Tier::FollowUp || !finding.focused {
        return false;
    }
    if !added_files.contains(finding.file.as_str()) {
        return false;
    }
    let Some(check) = &finding.check else {
        return false;
    };
    check.holds == Holds::Yes && check.cause == Cause::Before && check.intent != Intent::Stated
}

/// Select eligible Follow-up candidates in report order, bounded by normal
/// checker limits.
pub fn second_opinion_eligible_candidates<'a>(
    findings: &'a [Finding],
    added_files: &HashSet<&str>,
) -> Vec<&'a Finding> {
    findings
        .iter()
        .filter(|finding| second_opinion_is_eligible(finding, added_files))
        .take(MAX_CHECKED)
        .collect()
}

fn snapshot_is_fresh(scope: &ChangeScope, git: &Path, reviewed_tree: Option<&str>) -> bool {
    let Some(expected_tree) = reviewed_tree else {
        return false;
    };
    let Ok(head_out) = scope::git(&scope.worktree, git, &["rev-parse", "HEAD"]) else {
        return false;
    };
    if head_out.trim() != scope.head {
        return false;
    }
    scope::reviewed_tree(&scope.worktree, git).as_deref() == Some(expected_tree)
}

fn stale_second_opinion_record(
    report: &ReviewReport,
    candidates: &[&Finding],
    batches_attempted: usize,
    batches_failed: usize,
    elapsed_ms: u64,
) -> second_opinion::SecondOpinionReviewRecord {
    second_opinion::SecondOpinionReviewRecord {
        schema_version: second_opinion::SCHEMA_VERSION,
        review_id: report.id.clone(),
        ts_ms: crate::time::now_ms(),
        agent: second_opinion::SECOND_OPINION_AGENT_NAME.to_owned(),
        model: second_opinion::SECOND_OPINION_MODEL.to_owned(),
        effort: second_opinion::SECOND_OPINION_EFFORT.to_owned(),
        eligible_count: candidates.len(),
        batches_attempted,
        batches_failed,
        elapsed_ms,
        status: second_opinion::ReviewOutcome::StaleSnapshot,
        failure_kind: Some(second_opinion::FailureKind::StaleSnapshot),
        candidates: candidates
            .iter()
            .map(|finding| second_opinion::CandidateRecord {
                finding_id: finding.id.clone(),
                status: second_opinion::CandidateStatus::Failed,
                holds: None,
                cause: None,
                intent: None,
                raw_tier: None,
                proposed_action: None,
                failure_kind: Some(second_opinion::FailureKind::StaleSnapshot),
                elapsed_ms: 0,
            })
            .collect(),
    }
}

fn saved_owner_actions_for_review(
    paths: &Paths,
    report: &ReviewReport,
) -> Vec<(String, second_opinion::OwnerAction)> {
    let repo = follow_ups::repository(report);
    follow_ups::decisions(paths, &repo)
        .into_iter()
        .filter(|decision| decision.review == report.id)
        .map(|decision| (decision.finding, follow_ups::owner_action(decision.action)))
        .collect()
}

/// Run the shadow second opinion on a complete first review and append its
/// metadata record to `change-review-second-opinion.jsonl`.
///
/// Takes `&ReviewReport` immutably and swallows all I/O and model errors so it
/// can never alter or fail a Change Review.
fn run_second_opinion_shadow(
    context: &AgentContext<'_>,
    paths: &Paths,
    scope: &ChangeScope,
    git: &Path,
    request_text: Option<&str>,
    report: &ReviewReport,
) {
    let log_path = paths.change_review_second_opinion_file();
    let added = scope.added_files();
    let candidates = second_opinion_eligible_candidates(&report.findings, &added);

    if !snapshot_is_fresh(scope, git, report.reviewed_tree.as_deref()) {
        let record = stale_second_opinion_record(report, &candidates, 0, 0, 0);
        second_opinion::append_review_and_reconcile(&log_path, record, || {
            saved_owner_actions_for_review(paths, report)
        });
        return;
    }

    if candidates.is_empty() {
        let record = second_opinion::SecondOpinionReviewRecord {
            schema_version: second_opinion::SCHEMA_VERSION,
            review_id: report.id.clone(),
            ts_ms: crate::time::now_ms(),
            agent: second_opinion::SECOND_OPINION_AGENT_NAME.to_owned(),
            model: second_opinion::SECOND_OPINION_MODEL.to_owned(),
            effort: second_opinion::SECOND_OPINION_EFFORT.to_owned(),
            eligible_count: 0,
            batches_attempted: 0,
            batches_failed: 0,
            elapsed_ms: 0,
            status: second_opinion::ReviewOutcome::Empty,
            failure_kind: None,
            candidates: Vec::new(),
        };
        let _ = second_opinion::append_event_to(
            &log_path,
            &second_opinion::SecondOpinionEvent::Review(record),
        );
        return;
    }

    let batches: Vec<&[&Finding]> = candidates.chunks(CHECK_BATCH).collect();
    let prompts: Vec<String> = batches
        .iter()
        .map(|batch| prompt::route_check_prompt(scope, request_text, batch))
        .collect();
    let batches_attempted = prompts.len();

    let started = Instant::now();
    let batch_results: Vec<(Result<String, second_opinion::FailureKind>, u64)> =
        std::thread::scope(|threads| {
            let running: Vec<_> = prompts
                .iter()
                .map(|prompt_text| {
                    threads.spawn(move || {
                        let t0 = Instant::now();
                        let out = settings::second_opinion_invocation(context, prompt_text)
                            .and_then(|inv| {
                                context.runner.run(&inv, &scope.worktree, CHECK_TIMEOUT)
                            })
                            .map_err(|err| second_opinion::classify_failure(&err));
                        (out, t0.elapsed().as_millis() as u64)
                    })
                })
                .collect();
            running
                .into_iter()
                .map(|thread| thread.join().unwrap_or((Err(second_opinion::FailureKind::Error), 0)))
                .collect()
        });
    let elapsed_ms = started.elapsed().as_millis() as u64;

    if !snapshot_is_fresh(scope, git, report.reviewed_tree.as_deref()) {
        let batches_failed = batch_results.iter().filter(|(res, _)| res.is_err()).count();
        let record = stale_second_opinion_record(
            report,
            &candidates,
            batches_attempted,
            batches_failed,
            elapsed_ms,
        );
        second_opinion::append_review_and_reconcile(&log_path, record, || {
            saved_owner_actions_for_review(paths, report)
        });
        return;
    }

    let mut sources = Sources::new(scope);
    let mut batches_failed = 0usize;
    let mut candidate_records = Vec::with_capacity(candidates.len());

    for (batch, (reply, batch_ms)) in batches.iter().zip(batch_results) {
        let batch_ids: HashSet<String> =
            batch.iter().map(|finding| finding.id.trim().to_uppercase()).collect();
        let parsed = match reply {
            Ok(printed) => match second_opinion::parse_batch_answers(&printed, &batch_ids) {
                Ok(map) => Ok(map),
                Err(kind) => {
                    batches_failed += 1;
                    Err(kind)
                }
            },
            Err(kind) => {
                batches_failed += 1;
                Err(kind)
            }
        };

        match parsed {
            Err(kind) => {
                for finding in *batch {
                    candidate_records.push(second_opinion::CandidateRecord {
                        finding_id: finding.id.clone(),
                        status: second_opinion::CandidateStatus::Failed,
                        holds: None,
                        cause: None,
                        intent: None,
                        raw_tier: None,
                        proposed_action: None,
                        failure_kind: Some(kind),
                        elapsed_ms: batch_ms,
                    });
                }
            }
            Ok(mut answers) => {
                for finding in *batch {
                    let key = finding.id.trim().to_uppercase();
                    match answers.remove(&key) {
                        None => candidate_records.push(second_opinion::CandidateRecord {
                            finding_id: finding.id.clone(),
                            status: second_opinion::CandidateStatus::Failed,
                            holds: None,
                            cause: None,
                            intent: None,
                            raw_tier: None,
                            proposed_action: None,
                            failure_kind: Some(second_opinion::FailureKind::MissingAnswer),
                            elapsed_ms: batch_ms,
                        }),
                        Some(Err(kind)) => {
                            candidate_records.push(second_opinion::CandidateRecord {
                                finding_id: finding.id.clone(),
                                status: second_opinion::CandidateStatus::Failed,
                                holds: None,
                                cause: None,
                                intent: None,
                                raw_tier: None,
                                proposed_action: None,
                                failure_kind: Some(kind),
                                elapsed_ms: batch_ms,
                            })
                        }
                        Some(Ok(answer)) => {
                            let quote_found = answer.intent != second_opinion::IntentVerdict::None
                                && sources.has_quote(&answer.source, &answer.quote, request_text);
                            let (raw_tier, proposed_action) = second_opinion::classify_verdict(
                                answer.holds,
                                answer.cause,
                                answer.intent,
                                quote_found,
                            );
                            candidate_records.push(second_opinion::CandidateRecord {
                                finding_id: finding.id.clone(),
                                status: second_opinion::CandidateStatus::Answered,
                                holds: Some(answer.holds),
                                cause: Some(answer.cause),
                                intent: Some(answer.intent),
                                raw_tier,
                                proposed_action: Some(proposed_action),
                                failure_kind: None,
                                elapsed_ms: batch_ms,
                            });
                        }
                    }
                }
            }
        }
    }

    let answered = candidate_records
        .iter()
        .filter(|candidate| candidate.status == second_opinion::CandidateStatus::Answered)
        .count();
    let first_failure = candidate_records.iter().find_map(|candidate| candidate.failure_kind);
    let status = if answered == candidate_records.len() {
        second_opinion::ReviewOutcome::Completed
    } else if answered > 0 {
        second_opinion::ReviewOutcome::Partial
    } else {
        second_opinion::ReviewOutcome::Failed
    };

    let record = second_opinion::SecondOpinionReviewRecord {
        schema_version: second_opinion::SCHEMA_VERSION,
        review_id: report.id.clone(),
        ts_ms: crate::time::now_ms(),
        agent: second_opinion::SECOND_OPINION_AGENT_NAME.to_owned(),
        model: second_opinion::SECOND_OPINION_MODEL.to_owned(),
        effort: second_opinion::SECOND_OPINION_EFFORT.to_owned(),
        eligible_count: candidates.len(),
        batches_attempted,
        batches_failed,
        elapsed_ms,
        status,
        failure_kind: if status == second_opinion::ReviewOutcome::Completed {
            None
        } else {
            first_failure
        },
        candidates: candidate_records,
    };
    second_opinion::append_review_and_reconcile(&log_path, record, || {
        saved_owner_actions_for_review(paths, report)
    });
}

#[cfg(test)]
mod tests;
