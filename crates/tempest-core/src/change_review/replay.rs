//! One stage of a review run again (the check, the reading question or the
//! harm question), on findings a review already has, to
//! compare agents, models and effort on the same input
//! (`AI_DOCS/change-review.md`, "Measuring one stage"). Nothing here runs in
//! a review.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::decide::{self, Sources};
use super::scope::ChangeScope;
use super::settings::{self, RunSettings};
use super::{
    CHECK_BATCH, CHECK_TIMEOUT, Check, Finding, Harm, MAX_CHECKED, MAX_FOLLOW_UPS_CHECKED, Reading,
    ReviewReport, Severity, Standing, Tier, WithheldAs, parse_checks, parse_harms, parse_readings,
    prompt,
};
use crate::pr::understanding::{AgentContext, ReviewAgentKind, agent_invocation};

/// Maximum findings a single review can send to the harm stage: everything
/// checked from Fix plus everything checked as a candidate follow-up.
pub const MAX_WEIGHED: usize = MAX_CHECKED + MAX_FOLLOW_UPS_CHECKED;

/// Recorded inputs of the harm ranking stage, saved with a report so offline
/// evaluation replay can re-run the exact batches, order and pre-sort keys
/// and map answers back to final report finding ids.
///
/// Stores identifiers, batch membership and answer status only — never
/// duplicates source code or finding prose.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HarmStageRecord {
    /// Findings sent to `prompt::harm_prompt`, in exact pre-sort order.
    pub inputs: Vec<HarmInputRecord>,
    /// Batch size (`CHECK_BATCH`) used when splitting `inputs`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub batch_size: Option<usize>,
    /// 0-based indices of harm batches whose agent run or JSON parse failed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failed_batches: Vec<usize>,
}

/// One finding as sent to the harm ranking stage.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HarmInputRecord {
    /// The pre-sort key sent to `harm_prompt` (for example `"F14"`).
    pub input_key: String,
    /// The finding's final id in `ReviewReport::findings` after settling and
    /// re-ordering (for example `"F3"`).
    pub finding_id: String,
    /// 0-based batch index in which this finding was sent to `harm_prompt`.
    pub batch: usize,
    /// Whether the original harm run applied an answer for `input_key`.
    pub answered: bool,
}

/// How a harm replay plan was obtained from a saved report.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarmReplayMode {
    /// Replayed from the report's recorded `harmStage` inputs (exact pre-sort
    /// keys, order, batch membership and original answer status).
    Exact,
    /// Reconstructed from an older report's final findings and check verdicts
    /// without recorded pre-sort keys, order or batch membership.
    Reconstructed,
}

impl HarmReplayMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::Reconstructed => "reconstructed",
        }
    }
}

/// One finding scheduled for harm replay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HarmReplayItem<'a> {
    /// Key placed in `harm_prompt` (`input_key` in exact mode; final
    /// `finding.id` in reconstructed mode).
    pub input_key: String,
    /// Final `finding.id` in `ReviewReport::findings`.
    pub finding_id: String,
    /// 0-based batch index.
    pub batch: usize,
    /// Whether the original review's harm stage answered this item (`Some(_)`
    /// in exact mode, `None` in reconstructed mode).
    pub originally_answered: Option<bool>,
    pub finding: &'a Finding,
    /// The checker's `why` passed as `"checked"` in `harm_prompt`.
    pub checked_why: &'a str,
}

/// Complete replay plan for the harm stage of one saved report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HarmReplayPlan<'a> {
    pub mode: HarmReplayMode,
    pub items: Vec<HarmReplayItem<'a>>,
    /// Indices into `items`, grouped by batch in execution order.
    pub batches: Vec<Vec<usize>>,
    /// Original failed harm batch indices (exact mode only).
    pub original_failed_batches: Vec<usize>,
    /// Structural or completeness mismatches detected while building the plan.
    pub mismatches: Vec<String>,
}

impl<'a> HarmReplayPlan<'a> {
    /// Final finding ids in replay order.
    pub fn finding_ids(&self) -> Vec<String> {
        self.items.iter().map(|item| item.finding_id.clone()).collect()
    }

    /// Pre-sort input keys for each batch.
    pub fn batch_asked(&self, batch_idx: usize) -> Vec<String> {
        self.batches
            .get(batch_idx)
            .map(|indices| indices.iter().map(|&idx| self.items[idx].input_key.clone()).collect())
            .unwrap_or_default()
    }

    /// Final finding ids for each batch.
    pub fn batch_finding_ids(&self, batch_idx: usize) -> Vec<String> {
        self.batches
            .get(batch_idx)
            .map(|indices| indices.iter().map(|&idx| self.items[idx].finding_id.clone()).collect())
            .unwrap_or_default()
    }
}

/// View of one saved stage run for validation and comparison.
#[derive(Clone, Debug)]
pub struct SavedStageRun<'a> {
    pub report: &'a str,
    pub stage: Option<&'a str>,
    pub mode: Option<HarmReplayMode>,
    pub expected_ids: &'a [String],
    pub mismatches: &'a [String],
    pub runs: &'a [BatchRun],
    pub placed: &'a BTreeMap<String, String>,
}

/// Overall status of comparing two saved stage-eval outputs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComparisonStatus {
    /// Both runs matched with recorded expectations and zero mismatches.
    Complete,
    /// Both runs matched internally with zero mismatches, but at least one
    /// report lacked recorded `expected_ids` on both sides so completeness
    /// requires validating both runs against the source reports.
    LegacyUnverified,
    /// Validation or alignment failed; `same`/`both` count only overlapping
    /// keys and must not be reported as unqualified agreement.
    Incomplete,
}

/// Result of comparing two saved stage-eval outputs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ComparisonResult {
    pub same: usize,
    pub both: usize,
    pub moves: BTreeMap<(String, String), usize>,
    pub mismatches: Vec<String>,
    /// Reports where neither run recorded `expected_ids` for non-empty
    /// placements/batches or untagged legacy runs, so matching keys alone
    /// cannot establish completeness without the source reports. Stage-tagged
    /// empty runs (`runs = []`, `placed = {}`) represent empty stages and are
    /// validated against source reports by `stage_eval`.
    pub unverified_reports: Vec<String>,
}

impl ComparisonResult {
    /// Whether this comparison is complete, legacy-unverified, or incomplete.
    pub fn status(&self) -> ComparisonStatus {
        if !self.mismatches.is_empty() {
            ComparisonStatus::Incomplete
        } else if !self.unverified_reports.is_empty() {
            ComparisonStatus::LegacyUnverified
        } else {
            ComparisonStatus::Complete
        }
    }

    /// True only when there are zero mismatches and no unverified legacy reports.
    pub fn is_complete(&self) -> bool {
        self.status() == ComparisonStatus::Complete
    }

    /// Format a summary line that avoids presenting incomplete or unverified
    /// overlap as unqualified agreement.
    pub fn summary(&self, label: &str) -> String {
        match self.status() {
            ComparisonStatus::Complete => {
                format!("Against {label}: same place for {} of {}", self.same, self.both)
            }
            ComparisonStatus::LegacyUnverified => format!(
                "Against {label}: same place for {} of {} (completeness unverified: {} legacy report(s) lack expected_ids)",
                self.same,
                self.both,
                self.unverified_reports.len()
            ),
            ComparisonStatus::Incomplete => format!(
                "Against {label}: MISMATCH ({} issue(s); overlapping agreement {}/{} is incomplete)",
                self.mismatches.len(),
                self.same,
                self.both
            ),
        }
    }
}

/// What one agent run cost, as far as the agent says. Claude's envelope
/// gives tokens and a price; Codex and Antigravity print neither.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Cost {
    pub usd: Option<f64>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    /// The models the agent says it used, by name.
    pub models: Vec<String>,
}

impl Cost {
    /// Read from what Claude printed with `--output-format json`.
    pub fn of_claude(printed: &str) -> Self {
        let Ok(envelope) = serde_json::from_str::<Value>(printed.trim()) else {
            return Self::default();
        };
        let usage = &envelope["usage"];
        let count = |key: &str| usage[key].as_u64().unwrap_or(0);
        Self {
            usd: envelope["total_cost_usd"].as_f64(),
            input_tokens: count("input_tokens"),
            output_tokens: count("output_tokens"),
            cache_read_tokens: count("cache_read_input_tokens"),
            cache_write_tokens: count("cache_creation_input_tokens"),
            models: envelope["modelUsage"]
                .as_object()
                .map(|models| models.keys().cloned().collect())
                .unwrap_or_default(),
        }
    }
}

/// One batch of the check, run once.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BatchRun {
    /// The keys of the findings the batch prompt asked about.
    pub asked: Vec<String>,
    /// Final report finding ids corresponding 1:1 to `asked`, when the prompt
    /// used pre-sort keys that differ from final report ids (exact harm
    /// replay). Empty means `asked` already holds final report ids.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub finding_ids: Vec<String>,
    pub printed: String,
    pub error: Option<String>,
    pub ms: u64,
    pub cost: Cost,
}

impl BatchRun {
    /// Final report finding ids for this batch in prompt order.
    pub fn effective_finding_ids(&self) -> Result<&[String], String> {
        if self.finding_ids.is_empty() {
            Ok(&self.asked)
        } else if self.finding_ids.len() == self.asked.len() {
            Ok(&self.finding_ids)
        } else {
            Err(format!(
                "batch findingIds length ({}) does not match asked length ({})",
                self.finding_ids.len(),
                self.asked.len()
            ))
        }
    }
}

/// Run `prompts`, each asking about the findings whose keys and final ids go
/// with it, at once, as a review runs a stage's batches, with `agent` told to
/// use `settings`.
fn batches_mapped(
    context: &AgentContext<'_>,
    worktree: &std::path::Path,
    agent: ReviewAgentKind,
    settings: &RunSettings,
    prompts: Vec<(Vec<String>, Vec<String>, String)>,
) -> Vec<BatchRun> {
    std::thread::scope(|threads| {
        let running: Vec<_> = prompts
            .into_iter()
            .map(|(asked, finding_ids, prompt)| {
                let finding_ids = if finding_ids == asked { Vec::new() } else { finding_ids };
                threads.spawn(move || {
                    let started = Instant::now();
                    let printed = agent_invocation(
                        agent,
                        context.config,
                        context.resolver,
                        context.secrets,
                        &prompt,
                    )
                    .map(|invocation| settings::apply(invocation, settings))
                    .and_then(|invocation| {
                        context.runner.run(&invocation, worktree, CHECK_TIMEOUT)
                    });
                    let ms = started.elapsed().as_millis() as u64;
                    match printed {
                        Ok(printed) => BatchRun {
                            asked,
                            finding_ids,
                            cost: if agent == ReviewAgentKind::Claude {
                                Cost::of_claude(&printed)
                            } else {
                                Cost::default()
                            },
                            printed,
                            error: None,
                            ms,
                        },
                        Err(error) => BatchRun {
                            asked,
                            finding_ids,
                            error: Some(error),
                            ms,
                            ..Default::default()
                        },
                    }
                })
            })
            .collect();
        running
            .into_iter()
            .map(|thread| {
                thread.join().unwrap_or_else(|_| BatchRun {
                    error: Some("The run panicked.".to_owned()),
                    ..Default::default()
                })
            })
            .collect()
    })
}

fn batches(
    context: &AgentContext<'_>,
    worktree: &std::path::Path,
    agent: ReviewAgentKind,
    settings: &RunSettings,
    prompts: Vec<(Vec<String>, String)>,
) -> Vec<BatchRun> {
    let mapped = prompts.into_iter().map(|(asked, prompt)| (asked, Vec::new(), prompt)).collect();
    batches_mapped(context, worktree, agent, settings, mapped)
}

fn ids(batch: &[&Finding]) -> Vec<String> {
    batch.iter().map(|finding| finding.id.clone()).collect()
}

/// Run the check, as a review does, on `findings` in batches, with `agent`
/// told to use `settings`. Returns each batch's run.
pub fn check(
    context: &AgentContext<'_>,
    scope: &ChangeScope,
    request: Option<&str>,
    findings: &[&Finding],
    agent: ReviewAgentKind,
    settings: &RunSettings,
) -> Vec<BatchRun> {
    let prompts = findings
        .chunks(CHECK_BATCH)
        .map(|batch| (ids(batch), prompt::check_prompt(scope, None, request, batch)))
        .collect();
    batches(context, &scope.worktree, agent, settings, prompts)
}

/// Ask, as a review does, whether each of `findings` (bound for Fix) is a
/// defect only under one reading of the request.
pub fn reading(
    context: &AgentContext<'_>,
    scope: &ChangeScope,
    request: Option<&str>,
    findings: &[&Finding],
    agent: ReviewAgentKind,
    settings: &RunSettings,
) -> Vec<BatchRun> {
    let prompts = findings
        .chunks(CHECK_BATCH)
        .map(|batch| (ids(batch), prompt::reading_prompt(scope, request, batch)))
        .collect();
    batches(context, &scope.worktree, agent, settings, prompts)
}

/// Ask, as a review does, how bad leaving each of `findings` (bound for
/// Ask first or Follow-ups, with the checker's reason) would be.
pub fn harm(
    context: &AgentContext<'_>,
    scope: &ChangeScope,
    findings: &[(&Finding, &str)],
    agent: ReviewAgentKind,
    settings: &RunSettings,
) -> Vec<BatchRun> {
    let prompts = findings
        .chunks(CHECK_BATCH)
        .map(|batch| {
            let asked = batch.iter().map(|(finding, _)| finding.id.clone()).collect();
            (asked, prompt::harm_prompt(scope, batch))
        })
        .collect();
    batches(context, &scope.worktree, agent, settings, prompts)
}

/// Build the per-batch harm prompts for `plan`, preserving each batch's exact
/// membership, ordering and prompt `input_key` while recording the mapped
/// final report `finding_id`s.
pub fn harm_prompts(
    scope: &ChangeScope,
    plan: &HarmReplayPlan<'_>,
) -> Vec<(Vec<String>, Vec<String>, String)> {
    plan.batches
        .iter()
        .map(|indices| {
            let asked: Vec<String> =
                indices.iter().map(|&idx| plan.items[idx].input_key.clone()).collect();
            let finding_ids: Vec<String> =
                indices.iter().map(|&idx| plan.items[idx].finding_id.clone()).collect();
            let keyed: Vec<(Finding, &str)> = indices
                .iter()
                .map(|&idx| {
                    let item = &plan.items[idx];
                    let mut finding = item.finding.clone();
                    finding.id = item.input_key.clone();
                    (finding, item.checked_why)
                })
                .collect();
            let refs: Vec<(&Finding, &str)> =
                keyed.iter().map(|(finding, why)| (finding, *why)).collect();
            let prompt = prompt::harm_prompt(scope, &refs);
            (asked, finding_ids, prompt)
        })
        .collect()
}

/// Run the harm stage for `plan`, preserving pre-sort prompt keys, order and
/// batch membership in exact mode and recording the final finding-id mapping
/// on each [`BatchRun`].
pub fn harm_for_plan(
    context: &AgentContext<'_>,
    scope: &ChangeScope,
    plan: &HarmReplayPlan<'_>,
    agent: ReviewAgentKind,
    settings: &RunSettings,
) -> Vec<BatchRun> {
    let prompts = harm_prompts(scope, plan);
    batches_mapped(context, &scope.worktree, agent, settings, prompts)
}

/// The id among `asked` that an answer's key names, as a review matches it.
fn named<'a>(asked: &'a [String], key: &str) -> Option<&'a String> {
    asked.iter().find(|id| id.eq_ignore_ascii_case(key.trim()))
}

fn named_index(asked: &[String], key: &str) -> Option<usize> {
    let trimmed = key.trim();
    asked.iter().position(|id| id.eq_ignore_ascii_case(trimmed))
}

/// The reading question's answers in `runs`, by finding id.
pub fn readings(runs: &[BatchRun]) -> HashMap<String, Reading> {
    let mut answers = HashMap::new();
    for run in runs.iter().filter(|run| run.error.is_none()) {
        let Ok(answered) = parse_readings(&run.printed) else { continue };
        for answer in answered {
            if let Some(id) = named(&run.asked, &answer.key) {
                answers.insert(id.clone(), answer.reading);
            }
        }
    }
    answers
}

/// The harm question's answers in `runs`, mapped back to final report finding
/// ids when a batch used pre-sort prompt keys.
pub fn harms(runs: &[BatchRun]) -> HashMap<String, Harm> {
    let mut answers = HashMap::new();
    for run in runs.iter().filter(|run| run.error.is_none()) {
        let Ok(effective_ids) = run.effective_finding_ids() else { continue };
        let Ok(answered) = parse_harms(&run.printed) else { continue };
        for answer in answered {
            if let Some(idx) = named_index(&run.asked, &answer.key) {
                answers.insert(effective_ids[idx].clone(), answer.harm);
            }
        }
    }
    answers
}

/// A saved check as the check itself left it, before the later questions.
fn before_questions(check: &Check) -> Check {
    Check { reading: Reading::One, harm: Harm::Unrated, harm_why: String::new(), ..check.clone() }
}

/// A saved check as it stood immediately before the harm question: keeping the
/// reading question's answer and clearing only harm fields.
fn before_harm(check: &Check) -> Check {
    Check { harm: Harm::Unrated, harm_why: String::new(), ..check.clone() }
}

/// Whether `finding` was carried forward from an earlier review without being
/// checked or weighed in this review round.
///
/// Architecture findings are regenerated and checked afresh on every round;
/// only `Resolved` ("gone") architecture findings are copied from the earlier
/// review without being checked again.
fn was_carried_from_earlier_round(finding: &Finding) -> bool {
    match &finding.carried {
        None => false,
        Some(carried) => !finding.architecture || carried.standing != Standing::StillPresent,
    }
}

/// Whether `finding` reached `Tier::Ask` through the rules/checker location
/// disagreement (`may_be_follow_up` before settling, checker answered
/// `holds=yes, cause=change, intent!=stated`).
fn is_location_based_ask(finding: &Finding, check_before_harm: &Check) -> bool {
    finding.tier == Tier::Ask
        && !finding.architecture
        && finding.severity >= Severity::Major
        && decide::would_be_fixed(check_before_harm)
}

/// Whether `finding`'s final report state and check verdict match a finding
/// that the harm stage weighs, without inspecting `check.harm` or
/// `check.harm_why`.
fn is_eligible_weighed_finding(finding: &Finding, check: &Check) -> bool {
    let before = before_harm(check);
    match (finding.tier, finding.withheld_as) {
        (Tier::Ask, _) => {
            decide::would_be_weighed(finding, &before) || is_location_based_ask(finding, &before)
        }
        (Tier::FollowUp, _) => decide::would_be_weighed(finding, &before),
        (Tier::Withheld, Some(WithheldAs::AlreadyDecided)) => {
            decide::would_be_weighed(finding, &before)
        }
        (Tier::Fix, _) | (Tier::Withheld, _) => false,
    }
}

/// Build a harm replay plan from `report`.
///
/// Uses [`HarmReplayMode::Exact`] when `report.harm_stage` was recorded (new
/// reports), preserving pre-sort keys, exact order, batch membership and
/// original missing-answer status while mapping back to final finding ids.
/// Falls back to [`HarmReplayMode::Reconstructed`] on older reports using final
/// tier and check evidence without selecting on `harm_why`.
pub fn harm_plan(report: &ReviewReport) -> HarmReplayPlan<'_> {
    let Some(record) = report.harm_stage.as_ref() else {
        return reconstruct_harm_plan(&report.findings);
    };
    exact_harm_plan(&report.findings, record)
}

fn exact_harm_plan<'a>(findings: &'a [Finding], record: &HarmStageRecord) -> HarmReplayPlan<'a> {
    let mut mismatches = Vec::new();
    let mut by_id: HashMap<&str, &Finding> = HashMap::new();
    for finding in findings {
        if by_id.insert(finding.id.as_str(), finding).is_some() {
            mismatches.push(format!("report contains duplicate finding id '{}'", finding.id));
        }
    }
    if record.batch_size == Some(0) {
        mismatches.push("harmStage batchSize must be greater than zero".to_owned());
    }
    let max_per_batch = record.batch_size.unwrap_or(CHECK_BATCH).max(1);
    if record.inputs.len() > MAX_WEIGHED {
        mismatches.push(format!(
            "harmStage records {} inputs, exceeding MAX_WEIGHED ({MAX_WEIGHED})",
            record.inputs.len()
        ));
    }

    let mut seen_input_keys: HashSet<String> = HashSet::new();
    let mut seen_finding_ids: HashSet<String> = HashSet::new();
    let mut items: Vec<HarmReplayItem<'a>> = Vec::with_capacity(record.inputs.len());
    let mut grouped: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    let mut prev_batch: Option<usize> = None;

    for (idx, entry) in record.inputs.iter().enumerate() {
        let input_key = entry.input_key.trim();
        let finding_id = entry.finding_id.trim();
        if input_key.is_empty() {
            mismatches.push(format!("harmStage entry #{idx} has an empty inputKey"));
            continue;
        }
        if finding_id.is_empty() {
            mismatches.push(format!("harmStage entry #{idx} ({input_key}) has an empty findingId"));
            continue;
        }
        let upper_key = input_key.to_uppercase();
        if !seen_input_keys.insert(upper_key) {
            mismatches.push(format!("harmStage has duplicate inputKey '{input_key}'"));
            continue;
        }
        if !seen_finding_ids.insert(finding_id.to_owned()) {
            mismatches.push(format!("harmStage has duplicate findingId '{finding_id}'"));
            continue;
        }
        match prev_batch {
            None if entry.batch != 0 => {
                mismatches.push(format!(
                    "harmStage batch indices should start at 0, found {} on '{input_key}'",
                    entry.batch
                ));
            }
            Some(prev) if entry.batch < prev => {
                mismatches.push(format!(
                    "harmStage batch index decreased from {prev} to {} on '{input_key}'",
                    entry.batch
                ));
            }
            Some(prev) if entry.batch > prev + 1 => {
                mismatches.push(format!(
                    "harmStage batch index skipped from {prev} to {} on '{input_key}'",
                    entry.batch
                ));
            }
            _ => {}
        }
        prev_batch = Some(entry.batch);

        let Some(&finding) = by_id.get(finding_id) else {
            mismatches.push(format!(
                "harmStage entry '{input_key}' -> '{finding_id}' references missing finding"
            ));
            continue;
        };
        if was_carried_from_earlier_round(finding) {
            mismatches.push(format!(
                "harmStage entry '{input_key}' -> '{finding_id}' references carried finding from an earlier review"
            ));
            continue;
        }
        let Some(check) = finding.check.as_ref() else {
            mismatches.push(format!(
                "harmStage entry '{input_key}' -> '{finding_id}' references unchecked finding"
            ));
            continue;
        };
        if !is_eligible_weighed_finding(finding, check) {
            mismatches.push(format!(
                "harmStage entry '{input_key}' -> '{finding_id}' references excluded finding (tier={:?}, withheldAs={:?})",
                finding.tier, finding.withheld_as
            ));
            continue;
        }

        let item_idx = items.len();
        items.push(HarmReplayItem {
            input_key: input_key.to_owned(),
            finding_id: finding.id.clone(),
            batch: entry.batch,
            originally_answered: Some(entry.answered),
            finding,
            checked_why: check.why.as_str(),
        });
        grouped.entry(entry.batch).or_default().push(item_idx);
    }

    let mut batches = Vec::with_capacity(grouped.len());
    for (batch_num, indices) in grouped {
        if indices.len() > max_per_batch {
            mismatches.push(format!(
                "harmStage batch {batch_num} has {} items, exceeding batchSize ({max_per_batch})",
                indices.len()
            ));
        }
        batches.push(indices);
    }

    let mut failed_batches = record.failed_batches.clone();
    failed_batches.sort_unstable();
    failed_batches.dedup();
    for &batch_num in &failed_batches {
        if batch_num >= batches.len() {
            mismatches.push(format!(
                "harmStage failedBatches references batch {batch_num}, but only {} batch(es) exist",
                batches.len()
            ));
        }
    }

    for finding in findings {
        if seen_finding_ids.contains(&finding.id) || was_carried_from_earlier_round(finding) {
            continue;
        }
        match finding.check.as_ref() {
            Some(check) if is_eligible_weighed_finding(finding, check) => {
                mismatches.push(format!(
                    "finding '{}' ({:?}) is eligible for harm ranking but missing from harmStage.inputs",
                    finding.id, finding.tier
                ));
            }
            None if matches!(finding.tier, Tier::Ask | Tier::FollowUp) => {
                mismatches.push(format!(
                    "finding '{}' ({:?}) has no check answer and is missing from harmStage.inputs",
                    finding.id, finding.tier
                ));
            }
            _ => {}
        }
    }

    HarmReplayPlan {
        mode: HarmReplayMode::Exact,
        items,
        batches,
        original_failed_batches: failed_batches,
        mismatches,
    }
}

fn reconstruct_harm_plan(findings: &[Finding]) -> HarmReplayPlan<'_> {
    let mut items = Vec::new();
    let mut mismatches = Vec::new();
    let mut location_asks = 0usize;
    let mut location_ask_capped = 0usize;
    let mut total_capped = 0usize;

    for finding in findings {
        if was_carried_from_earlier_round(finding) {
            continue;
        }
        let Some(check) = finding.check.as_ref() else {
            if matches!(finding.tier, Tier::Ask | Tier::FollowUp) {
                mismatches.push(format!(
                    "finding '{}' ({:?}) has no check answer and cannot be reconstructed for harm replay",
                    finding.id, finding.tier
                ));
            }
            continue;
        };
        let check_before_harm = before_harm(check);
        let eligible = match (finding.tier, finding.withheld_as) {
            (Tier::Ask, _) => {
                if decide::would_be_weighed(finding, &check_before_harm) {
                    true
                } else if is_location_based_ask(finding, &check_before_harm) {
                    if location_asks >= MAX_FOLLOW_UPS_CHECKED {
                        location_ask_capped += 1;
                        false
                    } else {
                        location_asks += 1;
                        true
                    }
                } else {
                    mismatches.push(format!(
                        "finding '{}' is under Ask first but its check verdict does not explain Ask placement",
                        finding.id
                    ));
                    false
                }
            }
            (Tier::FollowUp, _) => {
                if decide::would_be_weighed(finding, &check_before_harm) {
                    true
                } else {
                    mismatches.push(format!(
                        "finding '{}' is under Follow-ups but its check verdict does not explain Follow-up placement",
                        finding.id
                    ));
                    false
                }
            }
            (Tier::Withheld, Some(WithheldAs::AlreadyDecided)) => {
                decide::would_be_weighed(finding, &check_before_harm)
            }
            (Tier::Fix, _) | (Tier::Withheld, _) => false,
        };
        if !eligible {
            continue;
        }
        if items.len() >= MAX_WEIGHED {
            total_capped += 1;
            continue;
        }
        let batch = items.len() / CHECK_BATCH;
        items.push(HarmReplayItem {
            input_key: finding.id.clone(),
            finding_id: finding.id.clone(),
            batch,
            originally_answered: None,
            finding,
            checked_why: check.why.as_str(),
        });
    }

    if location_ask_capped > 0 {
        mismatches.push(format!(
            "{location_ask_capped} location-based Ask finding(s) exceeded MAX_FOLLOW_UPS_CHECKED ({MAX_FOLLOW_UPS_CHECKED}) during reconstruction"
        ));
    }
    if total_capped > 0 {
        mismatches.push(format!(
            "{total_capped} finding(s) exceeded MAX_WEIGHED ({MAX_WEIGHED}) during reconstruction"
        ));
    }

    let batches =
        (0..items.len()).collect::<Vec<_>>().chunks(CHECK_BATCH).map(|c| c.to_vec()).collect();
    HarmReplayPlan {
        mode: HarmReplayMode::Reconstructed,
        items,
        batches,
        original_failed_batches: Vec::new(),
        mismatches,
    }
}

/// The findings of a saved report that its check sent to the reading
/// question: those it would have put under Fix.
pub fn to_read(findings: &[Finding]) -> Vec<&Finding> {
    findings
        .iter()
        .filter(|finding| {
            finding
                .check
                .as_ref()
                .is_some_and(|check| decide::would_be_fixed(&before_questions(check)))
        })
        .collect()
}

/// Reconstructed findings of a saved report that its check sent to the harm
/// question, with the checker's reason.
///
/// Prefer [`harm_plan`] when a full [`ReviewReport`] is available so new
/// reports use recorded pre-sort keys, order and batch membership.
pub fn to_weigh(findings: &[Finding]) -> Vec<(&Finding, &str)> {
    reconstruct_harm_plan(findings)
        .items
        .into_iter()
        .map(|item| (item.finding, item.checked_why))
        .collect()
}

/// Validate a saved harm-stage replay against the report's [`HarmReplayPlan`].
pub fn validate_harm_saved(plan: &HarmReplayPlan<'_>, saved: &SavedStageRun<'_>) -> Vec<String> {
    let mut mismatches = Vec::new();
    let report = saved.report;

    for issue in &plan.mismatches {
        mismatches.push(format!("{report}: {issue}"));
    }
    for issue in saved.mismatches {
        mismatches.push(format!("{report}: saved run mismatch: {issue}"));
    }
    if let Some(stage) = saved.stage
        && stage != "harm"
    {
        mismatches.push(format!("{report}: saved stage is '{stage}', expected 'harm'"));
    }
    if let Some(mode) = saved.mode
        && mode != plan.mode
    {
        mismatches.push(format!(
            "{report}: saved replay mode is '{}', expected '{}'",
            mode.as_str(),
            plan.mode.as_str()
        ));
    }

    let expected_ids = plan.finding_ids();
    if !saved.expected_ids.is_empty() && saved.expected_ids != expected_ids {
        mismatches.push(format!(
            "{report}: saved expectedIds ({:?}) differ from plan ({:?})",
            saved.expected_ids, expected_ids
        ));
    }

    let expected_set: BTreeSet<&str> = expected_ids.iter().map(String::as_str).collect();
    let actual_set: BTreeSet<&str> = saved.placed.keys().map(String::as_str).collect();
    let missing: Vec<&str> = expected_set.difference(&actual_set).copied().collect();
    let extra: Vec<&str> = actual_set.difference(&expected_set).copied().collect();
    if !missing.is_empty() {
        mismatches.push(format!(
            "{report}: saved run is missing {} expected finding(s): {}",
            missing.len(),
            missing.join(", ")
        ));
    }
    if !extra.is_empty() {
        mismatches.push(format!(
            "{report}: saved run has {} unexpected finding(s): {}",
            extra.len(),
            extra.join(", ")
        ));
    }

    if saved.runs.len() != plan.batches.len() {
        mismatches.push(format!(
            "{report}: saved run has {} batch(es), expected {}",
            saved.runs.len(),
            plan.batches.len()
        ));
    } else {
        for (batch_idx, run) in saved.runs.iter().enumerate() {
            let expected_asked = plan.batch_asked(batch_idx);
            let expected_batch_ids = plan.batch_finding_ids(batch_idx);
            if run.asked != expected_asked {
                mismatches.push(format!(
                    "{report}: batch {batch_idx} asked keys ({:?}) differ from plan ({:?})",
                    run.asked, expected_asked
                ));
            }
            match run.effective_finding_ids() {
                Ok(actual_ids) => {
                    if actual_ids != expected_batch_ids.as_slice() {
                        mismatches.push(format!(
                            "{report}: batch {batch_idx} findingIds ({:?}) differ from plan ({:?})",
                            actual_ids, expected_batch_ids
                        ));
                    }
                }
                Err(error) => mismatches.push(format!("{report}: batch {batch_idx}: {error}")),
            }
        }
    }
    let prefix = format!("{report}: ");
    validate_failed_batch_placements(&prefix, saved, &mut mismatches);

    mismatches
}

fn find_duplicates(ids: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut dup_seen = HashSet::new();
    let mut duplicates = Vec::new();
    for id in ids {
        if !seen.insert(id.as_str()) && dup_seen.insert(id.as_str()) {
            duplicates.push(id.clone());
        }
    }
    duplicates
}

fn validate_sequence_against_expected(
    prefix: &str,
    label: &str,
    actual: &[String],
    expected: &[String],
    mismatches: &mut Vec<String>,
) {
    let before = mismatches.len();
    let duplicates = find_duplicates(actual);
    if !duplicates.is_empty() {
        mismatches.push(format!(
            "{prefix}{label} contain duplicate finding(s): {}",
            duplicates.join(", ")
        ));
    }
    let expected_set: BTreeSet<&str> = expected.iter().map(String::as_str).collect();
    let actual_set: BTreeSet<&str> = actual.iter().map(String::as_str).collect();
    let missing: Vec<&str> = expected_set.difference(&actual_set).copied().collect();
    let extra: Vec<&str> = actual_set.difference(&expected_set).copied().collect();
    if !missing.is_empty() {
        mismatches.push(format!(
            "{prefix}{label} are missing {} expected finding(s): {}",
            missing.len(),
            missing.join(", ")
        ));
    }
    if !extra.is_empty() {
        mismatches.push(format!(
            "{prefix}{label} contain {} unexpected finding(s): {}",
            extra.len(),
            extra.join(", ")
        ));
    }
    if mismatches.len() == before && actual != expected {
        mismatches.push(format!(
            "{prefix}{label} order ({actual:?}) differs from expected ({expected:?})"
        ));
    }
}

/// Validate that check or reading batches cover `expected_ids` once, in order,
/// using final finding ids directly as both `asked` keys and effective ids.
/// Failed batches (`run.error.is_some()`) remain valid as long as their asked
/// keys and effective ids cover the expected sequence.
fn validate_direct_stage_batches(
    prefix: &str,
    expected_ids: &[String],
    runs: &[BatchRun],
    mismatches: &mut Vec<String>,
) {
    let mut flattened_asked = Vec::new();
    let mut flattened_effective = Vec::new();
    let mut effective_err = false;
    let mut effective_differs_from_asked = false;

    for (batch_idx, run) in runs.iter().enumerate() {
        if run.asked.is_empty() {
            mismatches.push(format!("{prefix}batch {batch_idx} asked no findings"));
        }
        flattened_asked.extend(run.asked.iter().cloned());
        match run.effective_finding_ids() {
            Ok(actual_ids) => {
                if actual_ids != run.asked.as_slice() {
                    effective_differs_from_asked = true;
                    mismatches.push(format!(
                        "{prefix}batch {batch_idx} findingIds ({actual_ids:?}) differ from asked keys ({:?})",
                        run.asked
                    ));
                }
                flattened_effective.extend(actual_ids.iter().cloned());
            }
            Err(error) => {
                effective_err = true;
                mismatches.push(format!("{prefix}batch {batch_idx}: {error}"));
            }
        }
    }

    validate_sequence_against_expected(
        prefix,
        "batch asked keys",
        &flattened_asked,
        expected_ids,
        mismatches,
    );
    if !effective_err && effective_differs_from_asked && flattened_effective != expected_ids {
        validate_sequence_against_expected(
            prefix,
            "batch effective findingIds",
            &flattened_effective,
            expected_ids,
            mismatches,
        );
    }
}

fn uses_direct_batch_keys(stage: Option<&str>) -> bool {
    matches!(stage, Some("check" | "reading"))
}

fn validate_failed_batch_placements(
    prefix: &str,
    saved: &SavedStageRun<'_>,
    mismatches: &mut Vec<String>,
) {
    for (batch_idx, run) in saved.runs.iter().enumerate() {
        if run.error.is_none() {
            continue;
        }
        let Ok(effective_ids) = run.effective_finding_ids() else { continue };
        for id in effective_ids {
            if let Some(place) = saved.placed.get(id)
                && place != "unanswered"
            {
                mismatches.push(format!(
                    "{prefix}failed batch {batch_idx} has non-unanswered placement '{place}' for '{id}'"
                ));
            }
        }
    }
}

fn validate_side_in_comparison(
    name: &str,
    side: &str,
    saved: &SavedStageRun<'_>,
    expected_ids: Option<&[String]>,
    direct_batch_keys: bool,
    mismatches: &mut Vec<String>,
) {
    let prefix = format!("{name}: {side} ");
    if direct_batch_keys && let Some(mode) = saved.mode {
        mismatches
            .push(format!("{prefix}has harm replay mode '{}' on non-harm stage", mode.as_str()));
    }
    validate_failed_batch_placements(&prefix, saved, mismatches);
    if let Some(expected) = expected_ids {
        let expected_set: BTreeSet<&str> = expected.iter().map(String::as_str).collect();
        let actual_set: BTreeSet<&str> = saved.placed.keys().map(String::as_str).collect();
        let missing: Vec<&str> = expected_set.difference(&actual_set).copied().collect();
        let extra: Vec<&str> = actual_set.difference(&expected_set).copied().collect();
        if !missing.is_empty() {
            mismatches.push(format!(
                "{name}: {side} is missing {} expected finding(s): {}",
                missing.len(),
                missing.join(", ")
            ));
        }
        if !extra.is_empty() {
            mismatches.push(format!(
                "{name}: {side} has {} unexpected finding(s): {}",
                extra.len(),
                extra.join(", ")
            ));
        }
        if direct_batch_keys {
            validate_direct_stage_batches(&prefix, expected, saved.runs, mismatches);
        } else {
            let mut flattened_asked = Vec::new();
            let mut flattened_effective = Vec::new();
            let mut effective_err = false;
            for (batch_idx, run) in saved.runs.iter().enumerate() {
                if run.asked.is_empty() {
                    mismatches.push(format!("{prefix}batch {batch_idx} asked no findings"));
                }
                flattened_asked.extend(run.asked.iter().cloned());
                match run.effective_finding_ids() {
                    Ok(actual_ids) => flattened_effective.extend(actual_ids.iter().cloned()),
                    Err(error) => {
                        effective_err = true;
                        mismatches.push(format!("{prefix}batch {batch_idx}: {error}"));
                    }
                }
            }
            let asked_duplicates = find_duplicates(&flattened_asked);
            if !asked_duplicates.is_empty() {
                mismatches.push(format!(
                    "{prefix}batch asked keys contain duplicate finding(s): {}",
                    asked_duplicates.join(", ")
                ));
            }
            if !effective_err {
                validate_sequence_against_expected(
                    &prefix,
                    "batch effective findingIds",
                    &flattened_effective,
                    expected,
                    mismatches,
                );
            }
        }
        return;
    }

    // Neither side recorded expected_ids (for example legacy runs). Still verify
    // internal consistency between each side's batches and its placed map.
    let mut flattened_asked = Vec::new();
    let mut flattened_effective = Vec::new();
    let mut effective_err = false;
    for (batch_idx, run) in saved.runs.iter().enumerate() {
        if run.asked.is_empty() {
            mismatches.push(format!("{prefix}batch {batch_idx} asked no findings"));
        }
        flattened_asked.extend(run.asked.iter().cloned());
        match run.effective_finding_ids() {
            Ok(actual_ids) => {
                if direct_batch_keys && actual_ids != run.asked.as_slice() {
                    mismatches.push(format!(
                        "{prefix}batch {batch_idx} findingIds ({actual_ids:?}) differ from asked keys ({:?})",
                        run.asked
                    ));
                }
                flattened_effective.extend(actual_ids.iter().cloned());
            }
            Err(error) => {
                effective_err = true;
                mismatches.push(format!("{prefix}batch {batch_idx}: {error}"));
            }
        }
    }
    let asked_duplicates = find_duplicates(&flattened_asked);
    if !asked_duplicates.is_empty() {
        mismatches.push(format!(
            "{prefix}batch asked keys contain duplicate finding(s): {}",
            asked_duplicates.join(", ")
        ));
    }
    if !effective_err {
        let effective_duplicates = find_duplicates(&flattened_effective);
        if !effective_duplicates.is_empty() && flattened_effective != flattened_asked {
            mismatches.push(format!(
                "{prefix}batch effective findingIds contain duplicate finding(s): {}",
                effective_duplicates.join(", ")
            ));
        }
        let batch_set: BTreeSet<&str> = flattened_effective.iter().map(String::as_str).collect();
        let placed_set: BTreeSet<&str> = saved.placed.keys().map(String::as_str).collect();
        let placed_only: Vec<&str> = placed_set.difference(&batch_set).copied().collect();
        let batch_only: Vec<&str> = batch_set.difference(&placed_set).copied().collect();
        if !placed_only.is_empty() {
            mismatches.push(format!(
                "{prefix}placed finding(s) never asked in batches: {}",
                placed_only.join(", ")
            ));
        }
        if !batch_only.is_empty() {
            mismatches.push(format!(
                "{prefix}batch finding(s) missing from placed: {}",
                batch_only.join(", ")
            ));
        }
    }
}

/// Validate that a saved non-harm stage run covers the exact expected finding
/// ids in both placements and flattened batch keys/effective ids, in order and
/// without omissions, extras, duplicates or reordering.
pub fn validate_stage_placed(
    expected_stage: &str,
    expected_ids: &[String],
    saved: &SavedStageRun<'_>,
) -> Vec<String> {
    let mut mismatches = Vec::new();
    let report = saved.report;

    for issue in saved.mismatches {
        mismatches.push(format!("{report}: saved run mismatch: {issue}"));
    }
    if let Some(stage) = saved.stage
        && stage != expected_stage
    {
        mismatches.push(format!("{report}: saved stage is '{stage}', expected '{expected_stage}'"));
    }
    if let Some(mode) = saved.mode {
        mismatches.push(format!(
            "{report}: saved replay mode '{}' is not valid for stage '{expected_stage}'",
            mode.as_str()
        ));
    }
    if !saved.expected_ids.is_empty() && saved.expected_ids != expected_ids {
        mismatches.push(format!(
            "{report}: saved expectedIds ({:?}) differ from expected ({:?})",
            saved.expected_ids, expected_ids
        ));
    }
    let expected_set: BTreeSet<&str> = expected_ids.iter().map(String::as_str).collect();
    let actual_set: BTreeSet<&str> = saved.placed.keys().map(String::as_str).collect();
    let missing: Vec<&str> = expected_set.difference(&actual_set).copied().collect();
    let extra: Vec<&str> = actual_set.difference(&expected_set).copied().collect();
    if !missing.is_empty() {
        mismatches.push(format!(
            "{report}: saved run is missing {} expected finding(s): {}",
            missing.len(),
            missing.join(", ")
        ));
    }
    if !extra.is_empty() {
        mismatches.push(format!(
            "{report}: saved run has {} unexpected finding(s): {}",
            extra.len(),
            extra.join(", ")
        ));
    }
    let prefix = format!("{report}: ");
    validate_direct_stage_batches(&prefix, expected_ids, saved.runs, &mut mismatches);
    validate_failed_batch_placements(&prefix, saved, &mut mismatches);
    mismatches
}

/// Compare two saved stage-eval runs, checking report sets, saved mismatches,
/// stages, replay modes, expected id sets, finding sets and batch structure so
/// incomplete or corrupt comparisons are never scored silently as unqualified
/// agreement.
pub fn compare_stage_runs(
    here: &BTreeMap<String, SavedStageRun<'_>>,
    there: &BTreeMap<String, SavedStageRun<'_>>,
) -> ComparisonResult {
    let mut result = ComparisonResult::default();
    let here_reports: BTreeSet<&str> = here.keys().map(String::as_str).collect();
    let there_reports: BTreeSet<&str> = there.keys().map(String::as_str).collect();
    let only_here: Vec<&str> = here_reports.difference(&there_reports).copied().collect();
    let only_there: Vec<&str> = there_reports.difference(&here_reports).copied().collect();
    if !only_here.is_empty() {
        result.mismatches.push(format!(
            "comparison missing {} report(s) in other run: {}",
            only_here.len(),
            only_here.join(", ")
        ));
    }
    if !only_there.is_empty() {
        result.mismatches.push(format!(
            "comparison has {} extra report(s) in other run: {}",
            only_there.len(),
            only_there.join(", ")
        ));
    }

    for (name, run) in here {
        for issue in run.mismatches {
            result.mismatches.push(format!("{name}: this run has saved mismatch: {issue}"));
        }
    }
    for (name, other) in there {
        for issue in other.mismatches {
            result.mismatches.push(format!("{name}: other run has saved mismatch: {issue}"));
        }
    }

    for (name, run) in here {
        let Some(other) = there.get(name) else { continue };
        if let (Some(a), Some(b)) = (run.stage, other.stage)
            && a != b
        {
            result.mismatches.push(format!("{name}: stage mismatch ('{a}' here vs '{b}' there)"));
        }
        let modes_compatible = match (run.mode, other.mode) {
            (a, b) if a == b => true,
            (Some(HarmReplayMode::Reconstructed), None)
            | (None, Some(HarmReplayMode::Reconstructed)) => true,
            _ => false,
        };
        if !modes_compatible {
            let fmt =
                |mode: Option<HarmReplayMode>| mode.map_or("unspecified", HarmReplayMode::as_str);
            result.mismatches.push(format!(
                "{name}: replay mode mismatch ('{}' here vs '{}' there)",
                fmt(run.mode),
                fmt(other.mode)
            ));
        }

        if !run.expected_ids.is_empty()
            && !other.expected_ids.is_empty()
            && run.expected_ids != other.expected_ids
        {
            result.mismatches.push(format!(
                "{name}: expected_ids mismatch ({:?} here vs {:?} there)",
                run.expected_ids, other.expected_ids
            ));
        }

        let here_expected = (!run.expected_ids.is_empty())
            .then_some(run.expected_ids)
            .or_else(|| (!other.expected_ids.is_empty()).then_some(other.expected_ids));
        let there_expected = (!other.expected_ids.is_empty())
            .then_some(other.expected_ids)
            .or_else(|| (!run.expected_ids.is_empty()).then_some(run.expected_ids));

        if here_expected.is_none()
            && ((run.stage.is_none() && other.stage.is_none())
                || !run.placed.is_empty()
                || !other.placed.is_empty()
                || !run.runs.is_empty()
                || !other.runs.is_empty())
        {
            result.unverified_reports.push(name.clone());
        }

        let here_direct = uses_direct_batch_keys(run.stage.or(other.stage));
        let there_direct = uses_direct_batch_keys(other.stage.or(run.stage));
        validate_side_in_comparison(
            name,
            "this run",
            run,
            here_expected,
            here_direct,
            &mut result.mismatches,
        );
        validate_side_in_comparison(
            name,
            "other run",
            other,
            there_expected,
            there_direct,
            &mut result.mismatches,
        );

        let a_ids: BTreeSet<&str> = run.placed.keys().map(String::as_str).collect();
        let b_ids: BTreeSet<&str> = other.placed.keys().map(String::as_str).collect();
        let missing_there: Vec<&str> = a_ids.difference(&b_ids).copied().collect();
        let missing_here: Vec<&str> = b_ids.difference(&a_ids).copied().collect();
        if !missing_there.is_empty() {
            result.mismatches.push(format!(
                "{name}: other run is missing {} finding(s): {}",
                missing_there.len(),
                missing_there.join(", ")
            ));
        }
        if !missing_here.is_empty() {
            result.mismatches.push(format!(
                "{name}: this run is missing {} finding(s): {}",
                missing_here.len(),
                missing_here.join(", ")
            ));
        }

        if run.runs.len() != other.runs.len() {
            result.mismatches.push(format!(
                "{name}: batch count mismatch ({} here vs {} there)",
                run.runs.len(),
                other.runs.len()
            ));
        } else {
            for (batch_idx, (a_batch, b_batch)) in
                run.runs.iter().zip(other.runs.iter()).enumerate()
            {
                if a_batch.asked != b_batch.asked {
                    result.mismatches.push(format!(
                        "{name}: batch {batch_idx} prompt keys differ ({:?} here vs {:?} there)",
                        a_batch.asked, b_batch.asked
                    ));
                }
                if let (Ok(a_fids), Ok(b_fids)) =
                    (a_batch.effective_finding_ids(), b_batch.effective_finding_ids())
                    && a_fids != b_fids
                {
                    result.mismatches.push(format!(
                        "{name}: batch {batch_idx} findingIds differ ({:?} here vs {:?} there)",
                        a_fids, b_fids
                    ));
                }
            }
        }

        for (id, place) in run.placed {
            let Some(other_place) = other.placed.get(id) else { continue };
            result.both += 1;
            if place == other_place {
                result.same += 1;
            } else {
                *result.moves.entry((other_place.clone(), place.clone())).or_default() += 1;
            }
        }
    }

    result
}

/// The answers in `runs`, by finding id, read as a review reads them: only
/// an answer about a finding its own batch was asked about counts, and a
/// quotation is looked for where it is said to be.
pub fn answers(
    runs: &[BatchRun],
    scope: &ChangeScope,
    request: Option<&str>,
) -> HashMap<String, Check> {
    let mut sources = Sources::new(scope);
    let mut checks = HashMap::new();
    for run in runs.iter().filter(|run| run.error.is_none()) {
        let Ok(answered) = parse_checks(&run.printed) else { continue };
        for (id, mut check) in answered {
            if !run.asked.contains(&id) {
                continue;
            }
            check.quote_found = check.intent != super::Intent::None
                && sources.has_quote(&check.source, &check.quote, request);
            checks.insert(id, check);
        }
    }
    checks
}

/// Where `finding` would go on `check`'s answers alone, before the later
/// questions: `None` when the answer places nothing.
pub fn placement(finding: &Finding, check: &Check) -> Option<Tier> {
    decide::placement(finding, check)
}

/// What the checker was asked about in a saved report: the findings that
/// have a check, as they were before it.
pub fn checked(findings: &[Finding]) -> Vec<&Finding> {
    findings.iter().filter(|finding| finding.check.is_some()).collect()
}

#[cfg(test)]
mod tests {
    use super::super::scope::tests::{repository, scope};
    use super::super::{Carried, Cause, Consequence, Holds, Intent, Origin, Trigger};
    use super::*;

    fn synthetic_finding(id: &str, tier: Tier, check: Option<Check>) -> Finding {
        Finding {
            architecture: false,
            id: id.to_owned(),
            tier,
            severity: Severity::Major,
            title: format!("Finding {id}"),
            file: "src/lib.rs".to_owned(),
            line: 20,
            failure_scenario: format!("Scenario for {id}"),
            consequence: Consequence::WrongResult,
            trigger: Trigger::NormalUse,
            origin: Origin::Introduced,
            evidence: "line twenty".to_owned(),
            rule: String::new(),
            security: false,
            focused: false,
            reviewers: vec!["Claude".to_owned()],
            corroborated: false,
            grounded: true,
            why: String::new(),
            withheld_as: None,
            check,
            carried: None,
        }
    }

    fn synthetic_report(
        findings: Vec<Finding>,
        harm_stage: Option<HarmStageRecord>,
    ) -> ReviewReport {
        ReviewReport {
            schema_version: super::super::REPORT_SCHEMA_VERSION,
            id: "cr-replay-test".to_owned(),
            worktree: "/tmp/wt".to_owned(),
            repository: None,
            base_name: "main".to_owned(),
            base: "base".to_owned(),
            head: "head".to_owned(),
            created_at_ms: 1,
            files_changed: 1,
            additions: 1,
            deletions: 0,
            reviewers: Vec::new(),
            focused: None,
            checker: Some("Claude".to_owned()),
            request: None,
            invoked_by: None,
            reviewed_tree: None,
            round: None,
            harm_stage,
            findings,
            notes: Vec::new(),
        }
    }

    fn stated_ask_check(why: &str) -> Check {
        Check {
            holds: Holds::Yes,
            cause: Cause::Change,
            intent: Intent::Stated,
            quote: "intentional behaviour".to_owned(),
            source: "request".to_owned(),
            quote_found: true,
            why: why.to_owned(),
            harm: Harm::Serious,
            harm_why: "Serious consequence.".to_owned(),
            ..Default::default()
        }
    }

    fn open_reading_check(why: &str) -> Check {
        Check {
            holds: Holds::Yes,
            cause: Cause::Change,
            intent: Intent::None,
            reading: Reading::Open,
            passage: "keep compatibility".to_owned(),
            passage_source: "request".to_owned(),
            passage_found: true,
            other_reading: "only for existing callers".to_owned(),
            why: why.to_owned(),
            // Intentionally unanswered in the original harm run to prove
            // selection never relies on `harm` or `harm_why`.
            harm: Harm::Unrated,
            harm_why: String::new(),
            ..Default::default()
        }
    }

    fn location_ask_check(why: &str) -> Check {
        Check {
            holds: Holds::Yes,
            cause: Cause::Change,
            intent: Intent::None,
            reading: Reading::One,
            why: why.to_owned(),
            harm: Harm::Unrated,
            harm_why: String::new(),
            ..Default::default()
        }
    }

    fn follow_up_check(why: &str) -> Check {
        Check {
            holds: Holds::Yes,
            cause: Cause::Before,
            intent: Intent::None,
            why: why.to_owned(),
            harm: Harm::Unrated,
            harm_why: String::new(),
            ..Default::default()
        }
    }

    #[test]
    fn claudes_envelope_says_what_a_run_cost() {
        let printed = r#"{"type":"result","is_error":false,"result":"{}","total_cost_usd":0.42,
            "usage":{"input_tokens":12,"output_tokens":300,"cache_read_input_tokens":9000,"cache_creation_input_tokens":800},
            "modelUsage":{"claude-sonnet-5-5":{}}}"#;
        let cost = Cost::of_claude(printed);
        assert_eq!(cost.usd, Some(0.42));
        assert_eq!((cost.input_tokens, cost.output_tokens), (12, 300));
        assert_eq!((cost.cache_read_tokens, cost.cache_write_tokens), (9000, 800));
        assert_eq!(cost.models, ["claude-sonnet-5-5"]);
        assert_eq!(Cost::of_claude("not json"), Cost::default());
    }

    #[test]
    fn legacy_reconstruction_recovers_open_readings_location_ask_follow_up_and_respects_exclusions()
    {
        // Excluded Fix finding even with stray harm_why (must never select on harm_why).
        let fix_with_stray_harm = synthetic_finding(
            "F1",
            Tier::Fix,
            Some(Check {
                holds: Holds::Yes,
                cause: Cause::Change,
                intent: Intent::None,
                reading: Reading::One,
                why: "regular fix".to_owned(),
                harm: Harm::Serious,
                harm_why: "stray harm explanation on Fix".to_owned(),
                ..Default::default()
            }),
        );
        let unchecked_fix = synthetic_finding("F2", Tier::Fix, None);

        // Included Ask findings covering all 4 entry paths, including unanswered ones.
        let stated_ask = synthetic_finding("F3", Tier::Ask, Some(stated_ask_check("stated why")));
        let open_ask = synthetic_finding("F4", Tier::Ask, Some(open_reading_check("open why")));
        let new_path_ask = synthetic_finding(
            "F5",
            Tier::Ask,
            Some(Check {
                holds: Holds::Yes,
                cause: Cause::NewPath,
                why: "new path why".to_owned(),
                harm: Harm::Limited,
                harm_why: String::new(),
                ..Default::default()
            }),
        );
        let mut loc_ask = synthetic_finding("F6", Tier::Ask, Some(location_ask_check("loc why")));
        loc_ask.why = "it holds, and the check says this change caused it, but the rules had withheld it as not the change's".to_owned();

        // Still-present architecture Ask finding IS checked/weighed afresh each round.
        let mut arch_ask = synthetic_finding("F7", Tier::Ask, Some(stated_ask_check("arch why")));
        arch_ask.architecture = true;
        arch_ask.carried = Some(Carried {
            review: "cr-prev".to_owned(),
            id: "F1".to_owned(),
            rounds: 1,
            standing: Standing::StillPresent,
            ..Default::default()
        });

        // Carried non-architecture Ask finding was NOT weighed in this round -> excluded.
        let mut carried_ask =
            synthetic_finding("F8", Tier::Ask, Some(stated_ask_check("carried ask")));
        carried_ask.carried = Some(Carried {
            review: "cr-prev".to_owned(),
            id: "F2".to_owned(),
            rounds: 1,
            standing: Standing::Unchanged,
            ..Default::default()
        });

        // Included Follow-up (unanswered).
        let follow_up =
            synthetic_finding("F9", Tier::FollowUp, Some(follow_up_check("follow-up why")));

        // Carried Follow-up -> excluded.
        let mut carried_follow_up =
            synthetic_finding("F10", Tier::FollowUp, Some(follow_up_check("carried fu")));
        carried_follow_up.carried = Some(Carried {
            review: "cr-prev".to_owned(),
            id: "F3".to_owned(),
            rounds: 1,
            standing: Standing::Unchanged,
            ..Default::default()
        });

        // Non-carried AlreadyDecided Follow-up WAS weighed before settle withheld it.
        let mut already_decided =
            synthetic_finding("F11", Tier::Withheld, Some(follow_up_check("decided why")));
        already_decided.withheld_as = Some(WithheldAs::AlreadyDecided);

        // Carried AlreadyDecided Follow-up -> excluded.
        let mut carried_decided =
            synthetic_finding("F12", Tier::Withheld, Some(follow_up_check("carried decided")));
        carried_decided.withheld_as = Some(WithheldAs::AlreadyDecided);
        carried_decided.carried = Some(Carried {
            review: "cr-prev".to_owned(),
            id: "F4".to_owned(),
            rounds: 1,
            standing: Standing::Unchanged,
            ..Default::default()
        });

        // Excluded Withheld findings with stray harm_why.
        let mut unconfirmed = synthetic_finding(
            "F13",
            Tier::Withheld,
            Some(Check {
                holds: Holds::No,
                cause: Cause::Change,
                harm: Harm::Serious,
                harm_why: "stray".to_owned(),
                ..Default::default()
            }),
        );
        unconfirmed.withheld_as = Some(WithheldAs::Unconfirmed);

        let mut pre_existing_meant = synthetic_finding(
            "F14",
            Tier::Withheld,
            Some(Check {
                holds: Holds::Yes,
                cause: Cause::Before,
                intent: Intent::Stated,
                quote: "meant to behave this way".to_owned(),
                source: "README.md:1".to_owned(),
                quote_found: true,
                harm: Harm::Serious,
                harm_why: "stray".to_owned(),
                ..Default::default()
            }),
        );
        pre_existing_meant.withheld_as = Some(WithheldAs::PreExisting);

        let mut outside_fix = synthetic_finding(
            "F15",
            Tier::Withheld,
            Some(Check {
                holds: Holds::Yes,
                cause: Cause::Change,
                since_review: super::super::Since::ThereBefore,
                reviewed_found: true,
                harm: Harm::Serious,
                harm_why: "stray".to_owned(),
                ..Default::default()
            }),
        );
        outside_fix.withheld_as = Some(WithheldAs::OutsideFix);

        let mut resolved_arch =
            synthetic_finding("F16", Tier::Withheld, Some(stated_ask_check("old arch")));
        resolved_arch.architecture = true;
        resolved_arch.withheld_as = Some(WithheldAs::Resolved);
        resolved_arch.carried = Some(Carried {
            review: "cr-prev".to_owned(),
            id: "F5".to_owned(),
            rounds: 1,
            standing: Standing::Resolved,
            ..Default::default()
        });

        let report = synthetic_report(
            vec![
                fix_with_stray_harm,
                unchecked_fix,
                stated_ask,
                open_ask,
                new_path_ask,
                loc_ask,
                arch_ask,
                carried_ask,
                follow_up,
                carried_follow_up,
                already_decided,
                carried_decided,
                unconfirmed,
                pre_existing_meant,
                outside_fix,
                resolved_arch,
            ],
            None,
        );

        let plan = harm_plan(&report);
        assert_eq!(plan.mode, HarmReplayMode::Reconstructed);
        assert!(plan.mismatches.is_empty(), "unexpected mismatches: {:?}", plan.mismatches);
        assert_eq!(plan.finding_ids(), vec!["F3", "F4", "F5", "F6", "F7", "F9", "F11"]);
        assert!(plan.items.iter().all(|item| item.originally_answered.is_none()));
        assert_eq!(plan.batches, vec![vec![0, 1, 2, 3, 4, 5, 6]]);

        // `to_weigh` delegates to the fixed reconstruction too.
        let legacy_ids: Vec<&str> =
            to_weigh(&report.findings).into_iter().map(|(f, _)| f.id.as_str()).collect();
        assert_eq!(legacy_ids, vec!["F3", "F4", "F5", "F6", "F7", "F9", "F11"]);
    }

    #[test]
    fn exact_replay_preserves_pre_sort_keys_order_batches_and_maps_overlapping_ids() {
        let dir = repository();
        let change = scope(dir.path());

        // Final report has 11 findings: F1 is Fix, F2..=F11 are 10 weighed
        // findings across 2 batches (8 + 2). Pre-sort keys deliberately swap
        // and collide with final ids (for example pre-sort F11 -> final F2
        // and pre-sort F2 -> final F10).
        let mut findings =
            vec![synthetic_finding("F1", Tier::Fix, Some(location_ask_check("normal fix")))];
        findings.push(synthetic_finding("F2", Tier::Ask, Some(stated_ask_check("why 2"))));
        findings.push(synthetic_finding("F3", Tier::Ask, Some(open_reading_check("why 3"))));
        findings.push(synthetic_finding("F4", Tier::Ask, Some(location_ask_check("why 4"))));
        for n in 5..=9 {
            findings.push(synthetic_finding(
                &format!("F{n}"),
                Tier::Ask,
                Some(open_reading_check(&format!("why {n}"))),
            ));
        }
        findings.push(synthetic_finding("F10", Tier::FollowUp, Some(follow_up_check("why 10"))));
        findings.push(synthetic_finding("F11", Tier::FollowUp, Some(follow_up_check("why 11"))));

        // Recorded pre-sort order mixes Follow-ups and Asks across 2 batches.
        let recorded = vec![
            HarmInputRecord {
                input_key: "F11".into(),
                finding_id: "F2".into(),
                batch: 0,
                answered: true,
            },
            HarmInputRecord {
                input_key: "F2".into(),
                finding_id: "F10".into(),
                batch: 0,
                answered: true,
            },
            HarmInputRecord {
                input_key: "F15".into(),
                finding_id: "F3".into(),
                batch: 0,
                answered: false, // omitted in original reply
            },
            HarmInputRecord {
                input_key: "F4".into(),
                finding_id: "F5".into(),
                batch: 0,
                answered: true,
            },
            HarmInputRecord {
                input_key: "F6".into(),
                finding_id: "F6".into(),
                batch: 0,
                answered: true,
            },
            HarmInputRecord {
                input_key: "F7".into(),
                finding_id: "F7".into(),
                batch: 0,
                answered: true,
            },
            HarmInputRecord {
                input_key: "F8".into(),
                finding_id: "F8".into(),
                batch: 0,
                answered: true,
            },
            HarmInputRecord {
                input_key: "F9".into(),
                finding_id: "F9".into(),
                batch: 0,
                answered: true,
            },
            HarmInputRecord {
                input_key: "F20".into(),
                finding_id: "F4".into(),
                batch: 1,
                answered: false, // failed batch 1
            },
            HarmInputRecord {
                input_key: "F21".into(),
                finding_id: "F11".into(),
                batch: 1,
                answered: false, // failed batch 1
            },
        ];

        let report = synthetic_report(
            findings,
            Some(HarmStageRecord {
                inputs: recorded,
                batch_size: Some(CHECK_BATCH),
                failed_batches: vec![1],
            }),
        );

        let plan = harm_plan(&report);
        assert_eq!(plan.mode, HarmReplayMode::Exact);
        assert!(plan.mismatches.is_empty(), "unexpected mismatches: {:?}", plan.mismatches);
        assert_eq!(plan.batches, vec![vec![0, 1, 2, 3, 4, 5, 6, 7], vec![8, 9]]);
        assert_eq!(plan.original_failed_batches, vec![1]);
        assert_eq!(plan.items[2].originally_answered, Some(false));
        assert_eq!(plan.items[8].originally_answered, Some(false));

        let prompts = harm_prompts(&change, &plan);
        assert_eq!(prompts.len(), 2);
        // Batch 0 uses exact pre-sort keys in exact order, mapped to final ids.
        assert_eq!(prompts[0].0, vec!["F11", "F2", "F15", "F4", "F6", "F7", "F8", "F9"]);
        assert_eq!(prompts[0].1, vec!["F2", "F10", "F3", "F5", "F6", "F7", "F8", "F9"]);
        assert!(prompts[0].2.contains("\"key\": \"F11\""));
        assert!(prompts[0].2.contains("\"key\": \"F15\""));
        // Batch 1 uses exact pre-sort keys F20, F21 mapped to final F4, F11.
        assert_eq!(prompts[1].0, vec!["F20", "F21"]);
        assert_eq!(prompts[1].1, vec!["F4", "F11"]);
        assert!(prompts[1].2.contains("\"key\": \"F20\""));
        assert!(prompts[1].2.contains("\"key\": \"F21\""));

        // Replies use pre-sort keys (including lowercase/whitespace and a stray
        // key from the other batch, which must be ignored).
        let runs = vec![
            BatchRun {
                asked: prompts[0].0.clone(),
                finding_ids: prompts[0].1.clone(),
                printed: r#"{"findings":[
                    {"key":" f11 ","harm":"serious","because":"maps to final F2"},
                    {"key":"F2","harm":"limited","because":"maps to final F10"},
                    {"key":"F15","harm":"serious","because":"maps to final F3"},
                    {"key":"F20","harm":"serious","because":"wrong batch slip, must ignore"}
                ]}"#
                .to_owned(),
                error: None,
                ms: 10,
                cost: Cost::default(),
            },
            BatchRun {
                asked: prompts[1].0.clone(),
                finding_ids: prompts[1].1.clone(),
                printed: r#"{"findings":[
                    {"key":"F20","harm":"limited","because":"maps to final F4"},
                    {"key":"F21","harm":"serious","because":"maps to final F11"}
                ]}"#
                .to_owned(),
                error: None,
                ms: 12,
                cost: Cost::default(),
            },
        ];

        let mapped = harms(&runs);
        assert_eq!(mapped.get("F2"), Some(&Harm::Serious));
        assert_eq!(mapped.get("F10"), Some(&Harm::Limited));
        assert_eq!(mapped.get("F3"), Some(&Harm::Serious));
        // Batch 0's slip for F20 was ignored; Batch 1's answer for F20 mapped to final F4.
        assert_eq!(mapped.get("F4"), Some(&Harm::Limited));
        assert_eq!(mapped.get("F11"), Some(&Harm::Serious));
        // Unanswered keys in Batch 0 are absent from `mapped`.
        assert_eq!(mapped.get("F5"), None);
    }

    #[test]
    fn reconstruction_enforces_location_ask_and_total_caps() {
        let mut many_loc_asks = Vec::new();
        for i in 1..=(MAX_FOLLOW_UPS_CHECKED + 2) {
            many_loc_asks.push(synthetic_finding(
                &format!("F{i}"),
                Tier::Ask,
                Some(location_ask_check("loc")),
            ));
        }
        let report = synthetic_report(many_loc_asks, None);
        let plan = harm_plan(&report);
        assert_eq!(plan.mode, HarmReplayMode::Reconstructed);
        assert_eq!(plan.items.len(), MAX_FOLLOW_UPS_CHECKED);
        assert!(
            plan.mismatches.iter().any(|m| m.contains("MAX_FOLLOW_UPS_CHECKED")),
            "expected cap mismatch, got {:?}",
            plan.mismatches
        );

        let mut many_follow_ups = Vec::new();
        for i in 1..=(MAX_WEIGHED + 2) {
            many_follow_ups.push(synthetic_finding(
                &format!("F{i}"),
                Tier::FollowUp,
                Some(follow_up_check("fu")),
            ));
        }
        let report = synthetic_report(many_follow_ups, None);
        let plan = harm_plan(&report);
        assert_eq!(plan.items.len(), MAX_WEIGHED);
        assert!(
            plan.mismatches.iter().any(|m| m.contains("MAX_WEIGHED")),
            "expected total cap mismatch, got {:?}",
            plan.mismatches
        );
    }

    #[test]
    fn harm_plan_detects_corrupt_metadata_and_inconsistent_findings() {
        // Exact mode: missing eligible finding F2, dangling F99, excluded Fix F1,
        // and invalid failed_batches index.
        let report = synthetic_report(
            vec![
                synthetic_finding("F1", Tier::Fix, Some(location_ask_check("fix"))),
                synthetic_finding("F2", Tier::Ask, Some(open_reading_check("open"))),
                synthetic_finding("F3", Tier::FollowUp, Some(follow_up_check("fu"))),
            ],
            Some(HarmStageRecord {
                inputs: vec![
                    HarmInputRecord {
                        input_key: "F1".into(),
                        finding_id: "F1".into(),
                        batch: 0,
                        answered: true,
                    },
                    HarmInputRecord {
                        input_key: "F9".into(),
                        finding_id: "F99".into(),
                        batch: 2, // skipped batch 1
                        answered: false,
                    },
                    HarmInputRecord {
                        input_key: "F3".into(),
                        finding_id: "F3".into(),
                        batch: 2,
                        answered: true,
                    },
                ],
                batch_size: Some(CHECK_BATCH),
                failed_batches: vec![5],
            }),
        );
        let plan = harm_plan(&report);
        assert_eq!(plan.mode, HarmReplayMode::Exact);
        assert!(plan.mismatches.iter().any(|m| m.contains("excluded finding")));
        assert!(plan.mismatches.iter().any(|m| m.contains("references missing finding")));
        assert!(plan.mismatches.iter().any(|m| m.contains("batch index skipped")));
        assert!(plan.mismatches.iter().any(|m| m.contains("failedBatches references batch 5")));
        assert!(plan.mismatches.iter().any(|m| m.contains("finding 'F2'")));

        // Legacy mode: Ask finding whose check says holds=no is flagged.
        let bad_legacy = synthetic_report(
            vec![synthetic_finding(
                "F1",
                Tier::Ask,
                Some(Check { holds: Holds::No, ..Default::default() }),
            )],
            None,
        );
        let bad_plan = harm_plan(&bad_legacy);
        assert_eq!(bad_plan.mode, HarmReplayMode::Reconstructed);
        assert!(bad_plan.items.is_empty());
        assert!(bad_plan.mismatches.iter().any(|m| m.contains("does not explain Ask placement")));
    }

    #[test]
    fn empty_exact_record_is_distinguished_from_legacy_reconstruction() {
        let empty_exact = synthetic_report(
            vec![synthetic_finding("F1", Tier::Fix, Some(location_ask_check("fix")))],
            Some(HarmStageRecord {
                inputs: Vec::new(),
                batch_size: Some(CHECK_BATCH),
                failed_batches: Vec::new(),
            }),
        );
        let plan = harm_plan(&empty_exact);
        assert_eq!(plan.mode, HarmReplayMode::Exact);
        assert!(plan.items.is_empty());
        assert!(plan.mismatches.is_empty());

        let legacy = synthetic_report(empty_exact.findings.clone(), None);
        let legacy_plan = harm_plan(&legacy);
        assert_eq!(legacy_plan.mode, HarmReplayMode::Reconstructed);
        assert!(legacy_plan.items.is_empty());
        assert!(legacy_plan.mismatches.is_empty());
    }

    #[test]
    fn validation_and_comparison_detect_incomplete_or_mismatched_runs() {
        let report = synthetic_report(
            vec![
                synthetic_finding("F1", Tier::Ask, Some(stated_ask_check("stated"))),
                synthetic_finding("F2", Tier::Ask, Some(open_reading_check("open"))),
                synthetic_finding("F3", Tier::Ask, Some(location_ask_check("loc"))),
            ],
            Some(HarmStageRecord {
                inputs: vec![
                    HarmInputRecord {
                        input_key: "F4".into(),
                        finding_id: "F1".into(),
                        batch: 0,
                        answered: true,
                    },
                    HarmInputRecord {
                        input_key: "F5".into(),
                        finding_id: "F2".into(),
                        batch: 0,
                        answered: true,
                    },
                    HarmInputRecord {
                        input_key: "F6".into(),
                        finding_id: "F3".into(),
                        batch: 0,
                        answered: false,
                    },
                ],
                batch_size: Some(CHECK_BATCH),
                failed_batches: Vec::new(),
            }),
        );
        let plan = harm_plan(&report);
        assert!(plan.mismatches.is_empty());

        // Complete exact saved run validates cleanly.
        let complete_runs = vec![BatchRun {
            asked: vec!["F4".into(), "F5".into(), "F6".into()],
            finding_ids: vec!["F1".into(), "F2".into(), "F3".into()],
            ..Default::default()
        }];
        let complete_placed = BTreeMap::from([
            ("F1".to_owned(), "serious".to_owned()),
            ("F2".to_owned(), "limited".to_owned()),
            ("F3".to_owned(), "serious".to_owned()),
        ]);
        let expected_ids = vec!["F1".into(), "F2".into(), "F3".into()];
        let complete_view = SavedStageRun {
            report: "case-1.1",
            stage: Some("harm"),
            mode: Some(HarmReplayMode::Exact),
            expected_ids: &expected_ids,
            mismatches: &[],
            runs: &complete_runs,
            placed: &complete_placed,
        };
        assert!(validate_harm_saved(&plan, &complete_view).is_empty());

        // Incomplete stock saved run (dropped open reading F2 and location Ask F3).
        let stock_runs = vec![BatchRun {
            asked: vec!["F1".into()],
            finding_ids: Vec::new(),
            ..Default::default()
        }];
        let stock_placed = BTreeMap::from([("F1".to_owned(), "serious".to_owned())]);
        let stock_view = SavedStageRun {
            report: "case-1.1",
            stage: None,
            mode: None,
            expected_ids: &[],
            mismatches: &[],
            runs: &stock_runs,
            placed: &stock_placed,
        };
        let grade_mismatches = validate_harm_saved(&plan, &stock_view);
        assert!(
            grade_mismatches.iter().any(|m| m.contains("missing 2 expected finding(s): F2, F3")),
            "expected missing findings diagnostic, got {grade_mismatches:?}"
        );
        assert!(
            grade_mismatches.iter().any(|m| m.contains("asked keys")),
            "expected batch asked mismatch, got {grade_mismatches:?}"
        );

        // Comparing complete exact run against incomplete stock run flags mismatches.
        let here = BTreeMap::from([("case-1.1".to_owned(), complete_view.clone())]);
        let there = BTreeMap::from([("case-1.1".to_owned(), stock_view)]);
        let comparison = compare_stage_runs(&here, &there);
        assert!(!comparison.mismatches.is_empty());
        assert!(comparison.mismatches.iter().any(|m| m.contains("replay mode mismatch")));
        assert!(comparison.mismatches.iter().any(|m| m.contains("missing 2 finding(s): F2, F3")));
        assert!(comparison.mismatches.iter().any(|m| m.contains("prompt keys differ")));

        // Comparing two aligned exact runs succeeds with 0 mismatches and exact move counts.
        let repeat_placed = BTreeMap::from([
            ("F1".to_owned(), "serious".to_owned()),
            ("F2".to_owned(), "serious".to_owned()),
            ("F3".to_owned(), "serious".to_owned()),
        ]);
        let repeat_view = SavedStageRun { placed: &repeat_placed, ..complete_view.clone() };
        let aligned =
            compare_stage_runs(&BTreeMap::from([("case-1.1".to_owned(), repeat_view)]), &here);
        assert!(aligned.mismatches.is_empty(), "unexpected mismatches: {:?}", aligned.mismatches);
        assert_eq!(aligned.status(), ComparisonStatus::Complete);
        assert!(aligned.is_complete());
        assert_eq!((aligned.same, aligned.both), (2, 3));
        assert_eq!(aligned.moves.get(&("limited".to_owned(), "serious".to_owned())), Some(&1));
    }

    #[test]
    fn validate_stage_placed_enforces_check_and_reading_batch_coverage_order_and_keys() {
        let one_expected = vec!["F1".to_owned()];
        let two_expected = vec!["F1".to_owned(), "F2".to_owned()];
        let three_expected = vec!["F1".to_owned(), "F2".to_owned(), "F3".to_owned()];
        let placed_one = BTreeMap::from([("F1".to_owned(), "fix".to_owned())]);
        let placed_two = BTreeMap::from([
            ("F1".to_owned(), "fix".to_owned()),
            ("F2".to_owned(), "ask".to_owned()),
        ]);
        let placed_three_reading = BTreeMap::from([
            ("F1".to_owned(), "one".to_owned()),
            ("F2".to_owned(), "open".to_owned()),
            ("F3".to_owned(), "unanswered".to_owned()),
        ]);

        // Valid multi-batch reading run, including a model-omitted unanswered item.
        let valid_multi_runs = vec![
            BatchRun { asked: vec!["F1".into(), "F2".into()], ..Default::default() },
            BatchRun {
                asked: vec!["F3".into()],
                finding_ids: vec!["F3".into()], // redundant identical mapping is valid
                ..Default::default()
            },
        ];
        let valid_multi = SavedStageRun {
            report: "alpha.1",
            stage: Some("reading"),
            mode: None,
            expected_ids: &three_expected,
            mismatches: &[],
            runs: &valid_multi_runs,
            placed: &placed_three_reading,
        };
        assert!(
            validate_stage_placed("reading", &three_expected, &valid_multi).is_empty(),
            "valid multi-batch reading run should pass"
        );

        // Valid legacy run with absent optional fields (`stage: None`, `expected_ids: []`).
        let legacy_runs =
            vec![BatchRun { asked: vec!["F1".into(), "F2".into()], ..Default::default() }];
        let legacy_view = SavedStageRun {
            report: "legacy.1",
            stage: None,
            mode: None,
            expected_ids: &[],
            mismatches: &[],
            runs: &legacy_runs,
            placed: &placed_two,
        };
        assert!(
            validate_stage_placed("check", &two_expected, &legacy_view).is_empty(),
            "valid legacy check run without optional fields should pass"
        );

        // Valid empty stage (0 expected findings, 0 batches, empty placed).
        let empty_placed = BTreeMap::new();
        let empty_view = SavedStageRun {
            report: "empty.1",
            stage: Some("reading"),
            mode: None,
            expected_ids: &[],
            mismatches: &[],
            runs: &[],
            placed: &empty_placed,
        };
        assert!(validate_stage_placed("reading", &[], &empty_view).is_empty());

        // Failed batch with expected asked keys and unanswered placements is valid,
        // while an unanswered item that was never asked in any batch is rejected.
        let failed_runs = vec![BatchRun {
            asked: vec!["F1".into(), "F2".into()],
            error: Some("timed out".into()),
            ..Default::default()
        }];
        let unanswered_two = BTreeMap::from([
            ("F1".to_owned(), "unanswered".to_owned()),
            ("F2".to_owned(), "unanswered".to_owned()),
        ]);
        let failed_batch_view = SavedStageRun {
            report: "failed-batch.1",
            stage: Some("check"),
            mode: None,
            expected_ids: &two_expected,
            mismatches: &[],
            runs: &failed_runs,
            placed: &unanswered_two,
        };
        assert!(
            validate_stage_placed("check", &two_expected, &failed_batch_view).is_empty(),
            "failed batch that still asked expected IDs must be preserved as valid"
        );

        let never_asked_runs = vec![BatchRun { asked: vec!["F1".into()], ..Default::default() }];
        let never_asked_view = SavedStageRun {
            report: "never-asked.1",
            runs: &never_asked_runs,
            ..failed_batch_view.clone()
        };
        let never_asked_errs = validate_stage_placed("check", &two_expected, &never_asked_view);
        assert!(
            never_asked_errs
                .iter()
                .any(|e| e.contains("batch asked keys are missing 1") && e.contains("F2")),
            "unanswered item never asked in any batch must fail: {never_asked_errs:?}"
        );

        // Wrong batch key (expecting and placing F1, batch asked F2).
        let wrong_key_runs = vec![BatchRun { asked: vec!["F2".into()], ..Default::default() }];
        let wrong_key = SavedStageRun {
            report: "wrong-key.1",
            stage: Some("check"),
            mode: None,
            expected_ids: &one_expected,
            mismatches: &[],
            runs: &wrong_key_runs,
            placed: &placed_one,
        };
        let wrong_key_errs = validate_stage_placed("check", &one_expected, &wrong_key);
        assert!(
            wrong_key_errs.iter().any(|e| e.contains("missing 1 expected finding(s): F1")),
            "expected missing F1 diagnostic: {wrong_key_errs:?}"
        );
        assert!(
            wrong_key_errs.iter().any(|e| e.contains("unexpected finding(s): F2")),
            "expected unexpected F2 diagnostic: {wrong_key_errs:?}"
        );

        // Duplicate ID within a batch and across batches.
        let dup_in_batch = vec![BatchRun {
            asked: vec!["F1".into(), "F1".into(), "F2".into()],
            ..Default::default()
        }];
        let dup_errs = validate_stage_placed(
            "check",
            &two_expected,
            &SavedStageRun { runs: &dup_in_batch, ..legacy_view.clone() },
        );
        assert!(
            dup_errs.iter().any(|e| e.contains("duplicate finding(s): F1")),
            "expected duplicate diagnostic: {dup_errs:?}"
        );

        let dup_across_batches = vec![
            BatchRun { asked: vec!["F1".into()], ..Default::default() },
            BatchRun { asked: vec!["F1".into(), "F2".into()], ..Default::default() },
        ];
        let dup_across_errs = validate_stage_placed(
            "reading",
            &two_expected,
            &SavedStageRun {
                stage: Some("reading"),
                runs: &dup_across_batches,
                ..legacy_view.clone()
            },
        );
        assert!(
            dup_across_errs.iter().any(|e| e.contains("duplicate finding(s): F1")),
            "expected cross-batch duplicate diagnostic: {dup_across_errs:?}"
        );

        // Reordered within a batch and across batches.
        let reordered_single =
            vec![BatchRun { asked: vec!["F2".into(), "F1".into()], ..Default::default() }];
        let reordered_errs = validate_stage_placed(
            "check",
            &two_expected,
            &SavedStageRun { runs: &reordered_single, ..legacy_view.clone() },
        );
        assert!(
            reordered_errs.iter().any(|e| e.contains("order") && e.contains("differs")),
            "expected reorder diagnostic: {reordered_errs:?}"
        );

        let reordered_multi = vec![
            BatchRun { asked: vec!["F2".into()], ..Default::default() },
            BatchRun { asked: vec!["F1".into()], ..Default::default() },
        ];
        let reordered_multi_errs = validate_stage_placed(
            "reading",
            &two_expected,
            &SavedStageRun {
                stage: Some("reading"),
                runs: &reordered_multi,
                ..legacy_view.clone()
            },
        );
        assert!(
            reordered_multi_errs.iter().any(|e| e.contains("order") && e.contains("differs")),
            "expected cross-batch reorder diagnostic: {reordered_multi_errs:?}"
        );

        // Wrong effective findingIds (both wrong mapping and masked asked key).
        let wrong_effective = vec![BatchRun {
            asked: vec!["F1".into()],
            finding_ids: vec!["F2".into()],
            ..Default::default()
        }];
        let wrong_eff_errs = validate_stage_placed(
            "check",
            &one_expected,
            &SavedStageRun { runs: &wrong_effective, ..wrong_key.clone() },
        );
        assert!(
            wrong_eff_errs.iter().any(|e| e.contains("findingIds") && e.contains("asked keys")),
            "expected findingIds vs asked mismatch: {wrong_eff_errs:?}"
        );

        let masked_asked = vec![BatchRun {
            asked: vec!["F9".into()],
            finding_ids: vec!["F1".into()],
            ..Default::default()
        }];
        let masked_errs = validate_stage_placed(
            "reading",
            &one_expected,
            &SavedStageRun { stage: Some("reading"), runs: &masked_asked, ..wrong_key.clone() },
        );
        assert!(
            masked_errs.iter().any(|e| e.contains("findingIds") && e.contains("asked keys")),
            "expected masked asked key mismatch: {masked_errs:?}"
        );
        assert!(
            masked_errs.iter().any(|e| e.contains("batch asked keys are missing 1")),
            "expected missing asked key diagnostic: {masked_errs:?}"
        );

        // Length mismatch in findingIds and stray empty batch.
        let bad_len = vec![BatchRun {
            asked: vec!["F1".into()],
            finding_ids: vec!["F1".into(), "F2".into()],
            ..Default::default()
        }];
        let bad_len_errs = validate_stage_placed(
            "check",
            &one_expected,
            &SavedStageRun { runs: &bad_len, ..wrong_key.clone() },
        );
        assert!(bad_len_errs.iter().any(|e| e.contains("does not match asked length")));

        let stray_empty = vec![
            BatchRun { asked: vec!["F1".into()], ..Default::default() },
            BatchRun { asked: Vec::new(), ..Default::default() },
        ];
        let stray_errs = validate_stage_placed(
            "check",
            &one_expected,
            &SavedStageRun { runs: &stray_empty, ..wrong_key },
        );
        assert!(stray_errs.iter().any(|e| e.contains("asked no findings")));
    }

    #[test]
    fn validate_harm_saved_keeps_exact_reconstructed_and_failed_batch_semantics() {
        // Exact report with pre-sort keys and a failed replay batch.
        let exact_report = synthetic_report(
            vec![
                synthetic_finding("F1", Tier::Ask, Some(stated_ask_check("s1"))),
                synthetic_finding("F2", Tier::FollowUp, Some(follow_up_check("f2"))),
            ],
            Some(HarmStageRecord {
                inputs: vec![
                    HarmInputRecord {
                        input_key: "F9".into(),
                        finding_id: "F1".into(),
                        batch: 0,
                        answered: true,
                    },
                    HarmInputRecord {
                        input_key: "F10".into(),
                        finding_id: "F2".into(),
                        batch: 0,
                        answered: false,
                    },
                ],
                batch_size: Some(CHECK_BATCH),
                failed_batches: Vec::new(),
            }),
        );
        let exact_plan = harm_plan(&exact_report);
        assert_eq!(exact_plan.mode, HarmReplayMode::Exact);

        let failed_harm_runs = vec![BatchRun {
            asked: vec!["F9".into(), "F10".into()],
            finding_ids: vec!["F1".into(), "F2".into()],
            error: Some("provider 503".into()),
            ..Default::default()
        }];
        let unanswered = BTreeMap::from([
            ("F1".to_owned(), "unanswered".to_owned()),
            ("F2".to_owned(), "unanswered".to_owned()),
        ]);
        let expected = vec!["F1".to_owned(), "F2".to_owned()];
        let exact_saved = SavedStageRun {
            report: "harm-exact.1",
            stage: Some("harm"),
            mode: Some(HarmReplayMode::Exact),
            expected_ids: &expected,
            mismatches: &[],
            runs: &failed_harm_runs,
            placed: &unanswered,
        };
        assert!(
            validate_harm_saved(&exact_plan, &exact_saved).is_empty(),
            "exact harm replay with pre-sort keys and failed batch should validate cleanly"
        );

        // Reconstructed legacy harm report with legacy saved run (optional fields absent).
        let mut legacy_report = exact_report;
        legacy_report.harm_stage = None;
        let legacy_plan = harm_plan(&legacy_report);
        assert_eq!(legacy_plan.mode, HarmReplayMode::Reconstructed);
        let legacy_harm_runs =
            vec![BatchRun { asked: vec!["F1".into(), "F2".into()], ..Default::default() }];
        let legacy_saved = SavedStageRun {
            report: "harm-legacy.1",
            stage: None,
            mode: None,
            expected_ids: &[],
            mismatches: &[],
            runs: &legacy_harm_runs,
            placed: &unanswered,
        };
        assert!(
            validate_harm_saved(&legacy_plan, &legacy_saved).is_empty(),
            "reconstructed legacy harm run with absent optional fields should validate cleanly"
        );
    }

    #[test]
    fn compare_stage_runs_surfaces_saved_mismatches_contradictions_and_shared_omissions() {
        let f1_f2 = vec!["F1".to_owned(), "F2".to_owned()];
        let f1_f3 = vec!["F1".to_owned(), "F3".to_owned()];
        let f2_f1 = vec!["F2".to_owned(), "F1".to_owned()];
        let f1_only = vec!["F1".to_owned()];

        // 1. Two identical partial runs expecting F1 and F2 but placing/asking only F1.
        let partial_runs = vec![BatchRun { asked: vec!["F1".into()], ..Default::default() }];
        let partial_placed = BTreeMap::from([("F1".to_owned(), "fix".to_owned())]);
        let partial = SavedStageRun {
            report: "partial.1",
            stage: Some("check"),
            mode: None,
            expected_ids: &f1_f2,
            mismatches: &[],
            runs: &partial_runs,
            placed: &partial_placed,
        };
        let identical_partial = compare_stage_runs(
            &BTreeMap::from([("partial.1".to_owned(), partial.clone())]),
            &BTreeMap::from([("partial.1".to_owned(), partial)]),
        );
        assert_eq!(identical_partial.status(), ComparisonStatus::Incomplete);
        assert!(!identical_partial.is_complete());
        assert_eq!((identical_partial.same, identical_partial.both), (1, 1));
        assert!(
            identical_partial
                .mismatches
                .iter()
                .any(|m| m.contains("this run is missing 1 expected finding(s): F2")),
            "expected shared omission on primary side: {:?}",
            identical_partial.mismatches
        );
        assert!(
            identical_partial
                .mismatches
                .iter()
                .any(|m| m.contains("other run is missing 1 expected finding(s): F2")),
            "expected shared omission on other side: {:?}",
            identical_partial.mismatches
        );
        let summary = identical_partial.summary("baseline");
        assert!(summary.contains("MISMATCH") && summary.contains("is incomplete"), "{summary}");

        // 2. Complete run compared to a run with only a saved mismatch (baseline-only corruption).
        let clean = SavedStageRun {
            report: "clean.1",
            stage: Some("check"),
            mode: None,
            expected_ids: &f1_only,
            mismatches: &[],
            runs: &partial_runs,
            placed: &partial_placed,
        };
        let saved_err = vec!["wrong input".to_owned()];
        let flagged = SavedStageRun { mismatches: &saved_err, ..clean.clone() };
        let baseline_corrupt = compare_stage_runs(
            &BTreeMap::from([("clean.1".to_owned(), clean.clone())]),
            &BTreeMap::from([("clean.1".to_owned(), flagged)]),
        );
        assert_eq!(baseline_corrupt.status(), ComparisonStatus::Incomplete);
        assert!(
            baseline_corrupt
                .mismatches
                .iter()
                .any(|m| m.contains("other run has saved mismatch: wrong input")),
            "expected baseline saved mismatch: {:?}",
            baseline_corrupt.mismatches
        );
        assert!(baseline_corrupt.summary("baseline").contains("MISMATCH"));

        // 3. Contradictory expected_ids (both different set and different order).
        let runs_12 =
            vec![BatchRun { asked: vec!["F1".into(), "F2".into()], ..Default::default() }];
        let runs_21 =
            vec![BatchRun { asked: vec!["F2".into(), "F1".into()], ..Default::default() }];
        let placed_12 = BTreeMap::from([
            ("F1".to_owned(), "fix".to_owned()),
            ("F2".to_owned(), "ask".to_owned()),
        ]);
        let run_12 = SavedStageRun {
            report: "order.1",
            stage: Some("check"),
            mode: None,
            expected_ids: &f1_f2,
            mismatches: &[],
            runs: &runs_12,
            placed: &placed_12,
        };
        let run_21 = SavedStageRun { expected_ids: &f2_f1, runs: &runs_21, ..run_12.clone() };
        let contradictory = compare_stage_runs(
            &BTreeMap::from([("order.1".to_owned(), run_12.clone())]),
            &BTreeMap::from([("order.1".to_owned(), run_21)]),
        );
        assert_eq!(contradictory.status(), ComparisonStatus::Incomplete);
        assert!(
            contradictory.mismatches.iter().any(|m| m.contains("expected_ids mismatch")),
            "expected expected_ids contradiction: {:?}",
            contradictory.mismatches
        );

        let runs_13 =
            vec![BatchRun { asked: vec!["F1".into(), "F3".into()], ..Default::default() }];
        let placed_13 = BTreeMap::from([
            ("F1".to_owned(), "fix".to_owned()),
            ("F3".to_owned(), "ask".to_owned()),
        ]);
        let run_13 = SavedStageRun {
            expected_ids: &f1_f3,
            runs: &runs_13,
            placed: &placed_13,
            ..run_12.clone()
        };
        let diff_set = compare_stage_runs(
            &BTreeMap::from([("order.1".to_owned(), run_12.clone())]),
            &BTreeMap::from([("order.1".to_owned(), run_13)]),
        );
        assert_eq!(diff_set.status(), ComparisonStatus::Incomplete);
        assert!(diff_set.mismatches.iter().any(|m| m.contains("expected_ids mismatch")));

        // 4. Valid legacy comparison (absent optional fields on both sides): zero mismatches,
        //    but marked LegacyUnverified because matching keys alone cannot prove completeness.
        let legacy_a = SavedStageRun {
            report: "hist.1",
            stage: None,
            mode: None,
            expected_ids: &[],
            mismatches: &[],
            runs: &runs_12,
            placed: &placed_12,
        };
        let placed_12_alt = BTreeMap::from([
            ("F1".to_owned(), "fix".to_owned()),
            ("F2".to_owned(), "withheld".to_owned()),
        ]);
        let legacy_b = SavedStageRun { placed: &placed_12_alt, ..legacy_a.clone() };
        let legacy_cmp = compare_stage_runs(
            &BTreeMap::from([("hist.1".to_owned(), legacy_a.clone())]),
            &BTreeMap::from([("hist.1".to_owned(), legacy_b)]),
        );
        assert!(legacy_cmp.mismatches.is_empty(), "{:?}", legacy_cmp.mismatches);
        assert_eq!(legacy_cmp.status(), ComparisonStatus::LegacyUnverified);
        assert_eq!(legacy_cmp.unverified_reports, vec!["hist.1".to_owned()]);
        assert_eq!((legacy_cmp.same, legacy_cmp.both), (1, 2));
        assert!(legacy_cmp.summary("legacy").contains("completeness unverified"));

        // 5. Complete new run vs complete valid legacy run succeeds as Complete.
        let mixed_valid = compare_stage_runs(
            &BTreeMap::from([("order.1".to_owned(), run_12)]),
            &BTreeMap::from([(
                "order.1".to_owned(),
                SavedStageRun { report: "order.1", ..legacy_a },
            )]),
        );
        assert!(mixed_valid.mismatches.is_empty(), "{:?}", mixed_valid.mismatches);
        assert_eq!(mixed_valid.status(), ComparisonStatus::Complete);
        assert!(mixed_valid.is_complete());

        // 6. Two identical corrupt legacy runs (placed F1, asked F2) are still rejected.
        let corrupt_legacy_runs = vec![BatchRun { asked: vec!["F2".into()], ..Default::default() }];
        let corrupt_legacy = SavedStageRun {
            report: "bad-hist.1",
            stage: None,
            mode: None,
            expected_ids: &[],
            mismatches: &[],
            runs: &corrupt_legacy_runs,
            placed: &partial_placed,
        };
        let corrupt_legacy_cmp = compare_stage_runs(
            &BTreeMap::from([("bad-hist.1".to_owned(), corrupt_legacy.clone())]),
            &BTreeMap::from([("bad-hist.1".to_owned(), corrupt_legacy)]),
        );
        assert_eq!(corrupt_legacy_cmp.status(), ComparisonStatus::Incomplete);
        assert!(
            corrupt_legacy_cmp
                .mismatches
                .iter()
                .any(|m| m.contains("placed finding(s) never asked in batches: F1")),
            "expected corrupt legacy diagnostic: {:?}",
            corrupt_legacy_cmp.mismatches
        );

        // 7. Two identical partial exact harm runs expecting F1 and F2 are rejected.
        let partial_harm_runs = vec![BatchRun {
            asked: vec!["F9".into()],
            finding_ids: vec!["F1".into()],
            ..Default::default()
        }];
        let partial_harm_placed = BTreeMap::from([("F1".to_owned(), "serious".to_owned())]);
        let partial_harm = SavedStageRun {
            report: "harm-partial.1",
            stage: Some("harm"),
            mode: Some(HarmReplayMode::Exact),
            expected_ids: &f1_f2,
            mismatches: &[],
            runs: &partial_harm_runs,
            placed: &partial_harm_placed,
        };
        let harm_cmp = compare_stage_runs(
            &BTreeMap::from([("harm-partial.1".to_owned(), partial_harm.clone())]),
            &BTreeMap::from([("harm-partial.1".to_owned(), partial_harm)]),
        );
        assert_eq!(harm_cmp.status(), ComparisonStatus::Incomplete);
        assert!(
            harm_cmp
                .mismatches
                .iter()
                .any(|m| m
                    .contains("batch effective findingIds are missing 1 expected finding(s): F2")),
            "expected harm batch omission diagnostic: {:?}",
            harm_cmp.mismatches
        );

        // 8. A harm replay mode on a check/reading run must not disable direct-key checks.
        let spoofed_runs = vec![BatchRun {
            asked: vec!["X".into()],
            finding_ids: vec!["F1".into()],
            ..Default::default()
        }];
        let spoofed_check = SavedStageRun {
            report: "spoofed-check.1",
            stage: Some("check"),
            mode: Some(HarmReplayMode::Exact),
            expected_ids: &f1_only,
            mismatches: &[],
            runs: &spoofed_runs,
            placed: &partial_placed,
        };
        let spoofed_cmp = compare_stage_runs(
            &BTreeMap::from([("spoofed-check.1".to_owned(), spoofed_check.clone())]),
            &BTreeMap::from([("spoofed-check.1".to_owned(), spoofed_check.clone())]),
        );
        assert_eq!(spoofed_cmp.status(), ComparisonStatus::Incomplete);
        assert!(
            spoofed_cmp.mismatches.iter().any(|m| m.contains("harm replay mode 'exact'")),
            "expected contradictory mode diagnostic: {:?}",
            spoofed_cmp.mismatches
        );
        assert!(
            spoofed_cmp
                .mismatches
                .iter()
                .any(|m| m.contains("findingIds") && m.contains("asked keys")),
            "expected direct-key check to stay enforced: {:?}",
            spoofed_cmp.mismatches
        );
        let spoofed_direct = validate_stage_placed("check", &f1_only, &spoofed_check);
        assert!(
            spoofed_direct.iter().any(|m| m.contains("saved replay mode 'exact'")),
            "expected validate_stage_placed to reject harm mode on check: {spoofed_direct:?}"
        );

        // 9. Historical harm run (mode: None) compares cleanly with a current reconstructed
        //    harm run (mode: Some(Reconstructed)), while None vs Exact still fails.
        let harm_runs_12 =
            vec![BatchRun { asked: vec!["F1".into(), "F2".into()], ..Default::default() }];
        let harm_placed_12 = BTreeMap::from([
            ("F1".to_owned(), "serious".to_owned()),
            ("F2".to_owned(), "limited".to_owned()),
        ]);
        let current_reconstructed = SavedStageRun {
            report: "harm-recon.1",
            stage: Some("harm"),
            mode: Some(HarmReplayMode::Reconstructed),
            expected_ids: &f1_f2,
            mismatches: &[],
            runs: &harm_runs_12,
            placed: &harm_placed_12,
        };
        let legacy_harm_baseline = SavedStageRun {
            report: "harm-recon.1",
            stage: None,
            mode: None,
            expected_ids: &[],
            mismatches: &[],
            runs: &harm_runs_12,
            placed: &harm_placed_12,
        };
        let recon_vs_legacy = compare_stage_runs(
            &BTreeMap::from([("harm-recon.1".to_owned(), current_reconstructed)]),
            &BTreeMap::from([("harm-recon.1".to_owned(), legacy_harm_baseline)]),
        );
        assert!(recon_vs_legacy.mismatches.is_empty(), "{:?}", recon_vs_legacy.mismatches);
        assert_eq!(recon_vs_legacy.status(), ComparisonStatus::Complete);

        // 10. A failed batch with a non-unanswered placement is rejected.
        let failed_credited_runs = vec![BatchRun {
            asked: vec!["F1".into()],
            error: Some("timeout".into()),
            ..Default::default()
        }];
        let failed_credited = SavedStageRun {
            report: "failed-credit.1",
            stage: Some("check"),
            mode: None,
            expected_ids: &f1_only,
            mismatches: &[],
            runs: &failed_credited_runs,
            placed: &partial_placed, // "fix" despite batch error
        };
        let failed_credit_errs = validate_stage_placed("check", &f1_only, &failed_credited);
        assert!(
            failed_credit_errs
                .iter()
                .any(|m| m.contains("failed batch 0 has non-unanswered placement 'fix'")),
            "expected failed-batch placement check: {failed_credit_errs:?}"
        );
    }
}
