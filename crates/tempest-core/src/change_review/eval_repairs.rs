//! Offline linking of external executable repair outcomes to Change Review
//! evaluation grades.
//!
//! Tempest **never** executes repository-supplied checks or untrusted test
//! commands here. An external offline repair harness writes a JSON file
//! conforming to [`RepairOutcomesFile`] (`schemaVersion: 1`), keyed by stable
//! review identifiers (`caseId`, `repeat`, optional `reportId`, `defectIndex`,
//! and `findingIds`). This module validates that file and links it to graded
//! reviews while keeping review credit, harness validity (baseline failure and
//! positive control pass), post-repair outcomes (including multi-path partial
//! coverage), unrelated regressions, and missing evidence strictly separate.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::eval::{CaseGrade, CreditStatus, MissingReport, ReportSlot};

/// Schema version for offline executable repair outcome files.
pub const REPAIR_OUTCOMES_SCHEMA_VERSION: u32 = 1;

/// Machine-readable input file produced by an external offline repair harness.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepairOutcomesFile {
    pub schema_version: u32,
    #[serde(default)]
    pub outcomes: Vec<RepairOutcomeRecord>,
}

/// Source of a repair outcome. Only executable checks are accepted; model
/// approval is explicitly rejected so a patch is never silently granted credit
/// because a model approved it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepairEvidenceKind {
    #[default]
    Executable,
    ModelApproval,
}

/// Tri-state (plus error) outcome of an executable check or harness control.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Pass,
    Fail,
    #[default]
    Missing,
    Error,
}

/// Post-repair executable outcome for the required defect itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepairStatus {
    /// All required-defect executable checks passed after applying the repair.
    Verified,
    /// Required defect spans multiple paths/checks and only a subset passed.
    Partial,
    /// Repair was applied and tested, but failed the required-defect check(s).
    Failed,
    /// Fixer produced no applicable edit.
    NoEdit,
    /// Repair attempt could not be scored (apply/build/harness error).
    Unscored,
    /// No post-repair executable outcome was recorded.
    #[default]
    Missing,
}

/// Unrelated regression / guard check outcome, kept separate from the
/// required-defect check.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegressionStatus {
    /// Unrelated regression checks ran and passed with zero regressions.
    None,
    /// One or more unrelated regression checks failed.
    Detected,
    /// Unrelated regression checks were not run or not reported.
    #[default]
    Missing,
}

/// Per-path executable check outcome when a defect spans multiple paths.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PathCheckOutcome {
    pub path: String,
    pub status: CheckStatus,
}

/// One offline executable repair attempt record keyed by stable identifiers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepairOutcomeRecord {
    /// Matches `EvalCase::id` / `CaseGrade::id`.
    pub case_id: String,
    /// 1-based repeat index matching `CaseGrade::repeat`.
    pub repeat: usize,
    /// Optional stable report ID matching `ReviewReport::id` / `CaseGrade::report_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_id: Option<String>,
    /// 0-based index into `EvalCase::defects`.
    pub defect_index: usize,
    /// Finding IDs from the review report provided to the fixer.
    #[serde(default)]
    pub finding_ids: Vec<String>,
    /// Optional attempt identifier to keep repeated repair attempts distinct.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<String>,
    /// Optional model/treatment label for offline analysis.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Must be `executable`. `model_approval` is rejected.
    #[serde(default)]
    pub evidence_kind: RepairEvidenceKind,
    /// Executable check on unpatched baseline (`fail` confirms reproduction).
    #[serde(default)]
    pub baseline: CheckStatus,
    /// Executable check on known-good control (`pass` confirms check validity).
    #[serde(default)]
    pub positive_control: CheckStatus,
    /// Actual post-repair outcome for the required defect.
    #[serde(default)]
    pub repair: RepairStatus,
    /// Optional count of required-defect paths that passed (for multi-path defects).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths_passed: Option<usize>,
    /// Optional total number of required-defect paths checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths_total: Option<usize>,
    /// Optional named per-path check outcomes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub path_outcomes: Vec<PathCheckOutcome>,
    /// Separate unrelated-regression check status.
    #[serde(default)]
    pub regressions: RegressionStatus,
    /// Optional count of failing unrelated regression checks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regression_count: Option<usize>,
}

/// Parse and validate an offline executable repair outcomes JSON file.
pub fn load_repair_outcomes(text: &str) -> Result<Vec<RepairOutcomeRecord>, String> {
    let file: RepairOutcomesFile = serde_json::from_str(text)
        .map_err(|error| format!("Cannot read repair outcomes: {error}"))?;
    if file.schema_version != REPAIR_OUTCOMES_SCHEMA_VERSION {
        return Err(format!(
            "Unsupported repair outcomes schemaVersion {} (expected {REPAIR_OUTCOMES_SCHEMA_VERSION})",
            file.schema_version
        ));
    }
    let mut seen_attempts: BTreeSet<(String, usize, Option<String>, usize, String)> =
        BTreeSet::new();
    for (idx, record) in file.outcomes.iter().enumerate() {
        validate_outcome(idx, record, &mut seen_attempts)?;
    }
    Ok(file.outcomes)
}

fn validate_outcome(
    idx: usize,
    record: &RepairOutcomeRecord,
    seen_attempts: &mut BTreeSet<(String, usize, Option<String>, usize, String)>,
) -> Result<(), String> {
    if record.case_id.trim().is_empty() {
        return Err(format!("repair outcome #{idx}: caseId must not be empty"));
    }
    let safe_case_id = record.case_id.escape_debug().to_string();
    if record.repeat == 0 {
        return Err(format!("repair outcome #{idx} ({safe_case_id}): repeat must be >= 1"));
    }
    if record.evidence_kind != RepairEvidenceKind::Executable {
        return Err(format!(
            "repair outcome #{idx} ({safe_case_id} #{} defect {}): model_approval outcomes cannot be linked as executable repair verification",
            record.repeat, record.defect_index
        ));
    }
    if let Some(attempt_id) = &record.attempt_id {
        if attempt_id.trim().is_empty() {
            return Err(format!(
                "repair outcome #{idx} ({safe_case_id} #{}): attemptId must not be empty when set",
                record.repeat
            ));
        }
        let key = (
            record.case_id.clone(),
            record.repeat,
            record.report_id.clone(),
            record.defect_index,
            attempt_id.clone(),
        );
        if !seen_attempts.insert(key) {
            let safe_attempt_id = attempt_id.escape_debug().to_string();
            return Err(format!(
                "repair outcome #{idx}: duplicate attemptId '{safe_attempt_id}' for {safe_case_id} #{} defect {}",
                record.repeat, record.defect_index
            ));
        }
    }
    if let (Some(passed), Some(total)) = (record.paths_passed, record.paths_total)
        && passed > total
    {
        return Err(format!(
            "repair outcome #{idx} ({safe_case_id} #{}): pathsPassed ({passed}) exceeds pathsTotal ({total})",
            record.repeat
        ));
    }
    let (effective_passed, effective_total) = if !record.path_outcomes.is_empty() {
        let total = record.path_outcomes.len();
        let passed = record.path_outcomes.iter().filter(|p| p.status == CheckStatus::Pass).count();
        if let Some(declared_total) = record.paths_total
            && declared_total != total
        {
            return Err(format!(
                "repair outcome #{idx} ({safe_case_id} #{}): pathsTotal ({declared_total}) does not match pathOutcomes length ({total})",
                record.repeat
            ));
        }
        if let Some(declared_passed) = record.paths_passed
            && declared_passed != passed
        {
            return Err(format!(
                "repair outcome #{idx} ({safe_case_id} #{}): pathsPassed ({declared_passed}) does not match passing pathOutcomes ({passed})",
                record.repeat
            ));
        }
        (Some(passed), Some(total))
    } else {
        (record.paths_passed, record.paths_total)
    };
    match record.repair {
        RepairStatus::Partial => {
            if effective_total == Some(0) {
                return Err(format!(
                    "repair outcome #{idx} ({safe_case_id} #{}): partial repair cannot have pathsTotal 0",
                    record.repeat
                ));
            }
            if effective_passed == Some(0) {
                return Err(format!(
                    "repair outcome #{idx} ({safe_case_id} #{}): partial repair must have pathsPassed > 0 (use 'failed' when 0 paths passed)",
                    record.repeat
                ));
            }
            if let (Some(passed), Some(total)) = (effective_passed, effective_total)
                && passed == total
            {
                return Err(format!(
                    "repair outcome #{idx} ({safe_case_id} #{}): partial repair cannot have all {passed}/{total} paths passing (use 'verified')",
                    record.repeat
                ));
            }
        }
        RepairStatus::Verified => {
            if effective_total == Some(0) {
                return Err(format!(
                    "repair outcome #{idx} ({safe_case_id} #{}): verified repair cannot have pathsTotal 0",
                    record.repeat
                ));
            }
            if let (Some(passed), Some(total)) = (effective_passed, effective_total)
                && passed < total
            {
                return Err(format!(
                    "repair outcome #{idx} ({safe_case_id} #{}): verified repair cannot have only {passed}/{total} paths passing (use 'partial')",
                    record.repeat
                ));
            }
        }
        _ => {}
    }
    match record.regressions {
        RegressionStatus::Detected if record.regression_count == Some(0) => {
            return Err(format!(
                "repair outcome #{idx} ({safe_case_id} #{}): regressions 'detected' cannot have regressionCount 0",
                record.repeat
            ));
        }
        RegressionStatus::None if record.regression_count.is_some_and(|n| n > 0) => {
            return Err(format!(
                "repair outcome #{idx} ({safe_case_id} #{}): regressions 'none' cannot have positive regressionCount",
                record.repeat
            ));
        }
        RegressionStatus::Missing if record.regression_count.is_some() => {
            return Err(format!(
                "repair outcome #{idx} ({safe_case_id} #{}): regressions 'missing' cannot declare regressionCount",
                record.repeat
            ));
        }
        _ => {}
    }
    Ok(())
}

/// Extract the set of finding IDs present in each loaded report slot, for
/// validating `findingIds` referenced by offline repair outcomes.
pub fn report_finding_id_map(
    slots: &BTreeMap<(String, usize), ReportSlot>,
) -> BTreeMap<(String, usize), BTreeSet<String>> {
    slots
        .iter()
        .filter_map(|(key, slot)| match slot {
            ReportSlot::Present(report) => {
                let ids = report.findings.iter().map(|f| f.id.clone()).collect();
                Some((key.clone(), ids))
            }
            _ => None,
        })
        .collect()
}

/// Why an offline repair outcome record could not be linked to a graded
/// required defect.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UnlinkReason {
    MissingReport,
    UnknownReview,
    UnknownOrNonRequiredDefect,
    ReportIdMismatch { expected: String, actual: String },
    UnknownFindingIds { finding_ids: Vec<String> },
}

/// An offline repair outcome record that failed validation against the graded
/// reviews and was isolated rather than silently dropped or mislinked.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnlinkedRepairOutcome {
    pub case_id: String,
    pub repeat: usize,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub report_id: Option<String>,
    pub defect_index: usize,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub attempt_id: Option<String>,
    pub reason: UnlinkReason,
}

/// One linked repair attempt for a specific `(case_id, repeat, defect_index)`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkedRepairAttempt {
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub attempt_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub model: Option<String>,
    pub finding_ids: Vec<String>,
    /// Subset of `finding_ids` that the evaluator matched to this defect (any tier).
    pub matched_defect_finding_ids: Vec<String>,
    /// Subset of `finding_ids` valid in the report but not matched to this defect.
    pub other_report_finding_ids: Vec<String>,
    pub baseline: CheckStatus,
    pub positive_control: CheckStatus,
    /// True only when `baseline == Fail` and `positive_control == Pass`.
    pub controls_valid: bool,
    pub repair: RepairStatus,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub paths_passed: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub paths_total: Option<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub path_outcomes: Vec<PathCheckOutcome>,
    pub regressions: RegressionStatus,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub regression_count: Option<usize>,
}

/// Executable repair evidence linked to one graded required defect, kept
/// alongside (and separate from) the review's credit basis.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkedDefectRepairs {
    pub case_id: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub repeat: Option<usize>,
    pub report_id: String,
    pub defect_index: usize,
    pub fix_credit: CreditStatus,
    pub shown_credit: CreditStatus,
    pub reported_credit: CreditStatus,
    pub matched_fix_finding_ids: Vec<String>,
    pub missing_evidence: bool,
    pub attempts: Vec<LinkedRepairAttempt>,
}

/// Separate executable repair outcome counts for a subset of attempts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RepairAttemptCounts {
    pub attempts: usize,
    pub baseline_failed: usize,
    pub baseline_passed: usize,
    pub baseline_missing_or_error: usize,
    pub positive_control_passed: usize,
    pub positive_control_failed: usize,
    pub positive_control_missing_or_error: usize,
    pub valid_controls: usize,
    pub verified: usize,
    pub verified_with_valid_controls: usize,
    pub partial: usize,
    pub failed: usize,
    pub no_edit: usize,
    pub unscored: usize,
    pub missing_repair: usize,
    pub regressions_none: usize,
    pub regressions_detected: usize,
    pub regressions_missing: usize,
}

impl RepairAttemptCounts {
    fn record(&mut self, attempt: &LinkedRepairAttempt) {
        self.attempts += 1;
        match attempt.baseline {
            CheckStatus::Fail => self.baseline_failed += 1,
            CheckStatus::Pass => self.baseline_passed += 1,
            CheckStatus::Missing | CheckStatus::Error => self.baseline_missing_or_error += 1,
        }
        match attempt.positive_control {
            CheckStatus::Pass => self.positive_control_passed += 1,
            CheckStatus::Fail => self.positive_control_failed += 1,
            CheckStatus::Missing | CheckStatus::Error => {
                self.positive_control_missing_or_error += 1
            }
        }
        if attempt.controls_valid {
            self.valid_controls += 1;
        }
        match attempt.repair {
            RepairStatus::Verified => {
                self.verified += 1;
                if attempt.controls_valid {
                    self.verified_with_valid_controls += 1;
                }
            }
            RepairStatus::Partial => self.partial += 1,
            RepairStatus::Failed => self.failed += 1,
            RepairStatus::NoEdit => self.no_edit += 1,
            RepairStatus::Unscored => self.unscored += 1,
            RepairStatus::Missing => self.missing_repair += 1,
        }
        match attempt.regressions {
            RegressionStatus::None => self.regressions_none += 1,
            RegressionStatus::Detected => self.regressions_detected += 1,
            RegressionStatus::Missing => self.regressions_missing += 1,
        }
    }
}

/// Executable repair counts partitioned by how the review obtained Fix credit
/// (`named`, `location_only`, or `missed`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RepairCreditSplit {
    pub named_defects: usize,
    pub named_missing_evidence: usize,
    pub named_attempts: RepairAttemptCounts,
    pub location_only_defects: usize,
    pub location_only_missing_evidence: usize,
    pub location_only_attempts: RepairAttemptCounts,
    pub missed_defects: usize,
    pub missed_missing_evidence: usize,
    pub missed_attempts: RepairAttemptCounts,
}

/// Summary of linked offline executable repair results.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RepairLinkSummary {
    pub required_defects_total: usize,
    pub defects_with_attempts: usize,
    pub defects_missing_evidence: usize,
    pub totals: RepairAttemptCounts,
    pub by_fix_credit: RepairCreditSplit,
    pub unlinked_outcomes: usize,
}

/// Complete linked repair report written alongside review grading.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RepairLinkReport {
    pub schema_version: u32,
    pub summary: RepairLinkSummary,
    pub defects: Vec<LinkedDefectRepairs>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unlinked: Vec<UnlinkedRepairOutcome>,
}

/// Link validated offline executable repair outcomes against graded reviews
/// using `(case_id, repeat, report_id, defect_index, finding_ids)`.
pub fn link_repair_outcomes(
    grades: &[CaseGrade],
    missing_reports: &[MissingReport],
    report_finding_ids: &BTreeMap<(String, usize), BTreeSet<String>>,
    outcomes: &[RepairOutcomeRecord],
) -> RepairLinkReport {
    let missing_keys: BTreeSet<(String, usize)> =
        missing_reports.iter().map(|m| (m.case_id.clone(), m.repeat)).collect();

    // Index graded required defects by (case_id, repeat, defect_index).
    let mut defects: Vec<LinkedDefectRepairs> = Vec::new();
    let mut review_keys: BTreeSet<(String, usize)> = BTreeSet::new();
    let mut defect_positions: BTreeMap<(String, usize, usize), usize> = BTreeMap::new();
    let mut matched_any_ids: Vec<BTreeSet<String>> = Vec::new();

    for grade in grades {
        let Some(repeat) = grade.repeat else {
            continue;
        };
        review_keys.insert((grade.id.clone(), repeat));
        for req in &grade.required_defects {
            let pos = defects.len();
            defect_positions.insert((grade.id.clone(), repeat, req.defect_index), pos);
            matched_any_ids.push(req.matches.iter().map(|m| m.finding_id.clone()).collect());
            defects.push(LinkedDefectRepairs {
                case_id: grade.id.clone(),
                repeat: grade.repeat,
                report_id: grade.report_id.clone(),
                defect_index: req.defect_index,
                fix_credit: req.fix.status,
                shown_credit: req.shown.status,
                reported_credit: req.reported.status,
                matched_fix_finding_ids: req.fix.finding_ids.clone(),
                missing_evidence: true,
                attempts: Vec::new(),
            });
        }
    }

    let mut unlinked = Vec::new();
    for record in outcomes {
        let review_key = (record.case_id.clone(), record.repeat);
        let defect_key = (record.case_id.clone(), record.repeat, record.defect_index);
        let Some(&pos) = defect_positions.get(&defect_key) else {
            let reason = if missing_keys.contains(&review_key) {
                UnlinkReason::MissingReport
            } else if review_keys.contains(&review_key) {
                UnlinkReason::UnknownOrNonRequiredDefect
            } else {
                UnlinkReason::UnknownReview
            };
            unlinked.push(UnlinkedRepairOutcome {
                case_id: record.case_id.clone(),
                repeat: record.repeat,
                report_id: record.report_id.clone(),
                defect_index: record.defect_index,
                attempt_id: record.attempt_id.clone(),
                reason,
            });
            continue;
        };

        let entry = &mut defects[pos];
        if let Some(actual_id) = &record.report_id
            && actual_id != &entry.report_id
        {
            unlinked.push(UnlinkedRepairOutcome {
                case_id: record.case_id.clone(),
                repeat: record.repeat,
                report_id: record.report_id.clone(),
                defect_index: record.defect_index,
                attempt_id: record.attempt_id.clone(),
                reason: UnlinkReason::ReportIdMismatch {
                    expected: entry.report_id.clone(),
                    actual: actual_id.clone(),
                },
            });
            continue;
        }

        if let Some(valid_ids) = report_finding_ids.get(&review_key) {
            let unknown: Vec<String> =
                record.finding_ids.iter().filter(|id| !valid_ids.contains(*id)).cloned().collect();
            if !unknown.is_empty() {
                unlinked.push(UnlinkedRepairOutcome {
                    case_id: record.case_id.clone(),
                    repeat: record.repeat,
                    report_id: record.report_id.clone(),
                    defect_index: record.defect_index,
                    attempt_id: record.attempt_id.clone(),
                    reason: UnlinkReason::UnknownFindingIds { finding_ids: unknown },
                });
                continue;
            }
        }

        let defect_matches = &matched_any_ids[pos];
        let matched_defect_finding_ids: Vec<String> =
            record.finding_ids.iter().filter(|id| defect_matches.contains(*id)).cloned().collect();
        let other_report_finding_ids: Vec<String> =
            record.finding_ids.iter().filter(|id| !defect_matches.contains(*id)).cloned().collect();
        let controls_valid =
            record.baseline == CheckStatus::Fail && record.positive_control == CheckStatus::Pass;

        entry.attempts.push(LinkedRepairAttempt {
            attempt_id: record.attempt_id.clone(),
            model: record.model.clone(),
            finding_ids: record.finding_ids.clone(),
            matched_defect_finding_ids,
            other_report_finding_ids,
            baseline: record.baseline,
            positive_control: record.positive_control,
            controls_valid,
            repair: record.repair,
            paths_passed: record.paths_passed,
            paths_total: record.paths_total,
            path_outcomes: record.path_outcomes.clone(),
            regressions: record.regressions,
            regression_count: record.regression_count,
        });
    }

    let mut summary = RepairLinkSummary {
        required_defects_total: defects.len(),
        unlinked_outcomes: unlinked.len(),
        ..Default::default()
    };
    for defect in &mut defects {
        defect.missing_evidence =
            !defect.attempts.iter().any(|a| a.repair != RepairStatus::Missing);
        if defect.missing_evidence {
            summary.defects_missing_evidence += 1;
        } else {
            summary.defects_with_attempts += 1;
        }
        match defect.fix_credit {
            CreditStatus::Named => {
                summary.by_fix_credit.named_defects += 1;
                if defect.missing_evidence {
                    summary.by_fix_credit.named_missing_evidence += 1;
                }
            }
            CreditStatus::LocationOnly => {
                summary.by_fix_credit.location_only_defects += 1;
                if defect.missing_evidence {
                    summary.by_fix_credit.location_only_missing_evidence += 1;
                }
            }
            CreditStatus::Missed => {
                summary.by_fix_credit.missed_defects += 1;
                if defect.missing_evidence {
                    summary.by_fix_credit.missed_missing_evidence += 1;
                }
            }
        }
        for attempt in &defect.attempts {
            summary.totals.record(attempt);
            match defect.fix_credit {
                CreditStatus::Named => summary.by_fix_credit.named_attempts.record(attempt),
                CreditStatus::LocationOnly => {
                    summary.by_fix_credit.location_only_attempts.record(attempt)
                }
                CreditStatus::Missed => summary.by_fix_credit.missed_attempts.record(attempt),
            }
        }
    }

    RepairLinkReport { schema_version: REPAIR_OUTCOMES_SCHEMA_VERSION, summary, defects, unlinked }
}

impl RepairLinkReport {
    /// Human-readable summary keeping review credit, harness controls,
    /// post-repair coverage, regressions, and missing evidence strictly apart.
    pub fn text(&self) -> String {
        let s = &self.summary;
        let t = &s.totals;
        let mut lines = vec![
            format!(
                "Offline executable repair outcomes ({} attempts linked across {} of {} required defects; {} missing evidence):",
                t.attempts,
                s.defects_with_attempts,
                s.required_defects_total,
                s.defects_missing_evidence
            ),
            format!(
                "  Controls:    baseline failed {}, passed {}, missing/error {} | positive control passed {}, failed {}, missing/error {} | both valid {}",
                t.baseline_failed,
                t.baseline_passed,
                t.baseline_missing_or_error,
                t.positive_control_passed,
                t.positive_control_failed,
                t.positive_control_missing_or_error,
                t.valid_controls
            ),
            format!(
                "  Post-repair: verified {} ({} with valid controls), partial {}, failed {}, no-edit {}, unscored {}, missing {}",
                t.verified,
                t.verified_with_valid_controls,
                t.partial,
                t.failed,
                t.no_edit,
                t.unscored,
                t.missing_repair
            ),
            format!(
                "  Regressions: none {}, detected {}, missing {}",
                t.regressions_none, t.regressions_detected, t.regressions_missing
            ),
        ];
        let split = &s.by_fix_credit;
        for (label, defects, missing, counts) in [
            ("Fix named", split.named_defects, split.named_missing_evidence, &split.named_attempts),
            (
                "Fix location-only",
                split.location_only_defects,
                split.location_only_missing_evidence,
                &split.location_only_attempts,
            ),
            (
                "Fix missed",
                split.missed_defects,
                split.missed_missing_evidence,
                &split.missed_attempts,
            ),
        ] {
            if defects > 0 || counts.attempts > 0 {
                lines.push(format!(
                    "  {label:<18} ({defects} defects, {missing} missing evidence): {} attempts -> verified {}, partial {}, failed {}, regressions {}",
                    counts.attempts,
                    counts.verified,
                    counts.partial,
                    counts.failed,
                    counts.regressions_detected
                ));
            }
        }
        if s.unlinked_outcomes > 0 {
            lines.push(format!(
                "  Unlinked repair outcomes (not silently matched): {}",
                s.unlinked_outcomes
            ));
        }
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::change_review::ReviewReport;
    use crate::change_review::eval::{self, Labels, load_cases, load_labels};

    fn synthetic_case_and_reports()
    -> (Vec<eval::EvalCase>, Labels, BTreeMap<(String, usize), ReportSlot>) {
        let cases = load_cases(
            &json!({
                "cases": [
                    {
                        "id": "syn-093", "kind": "real", "base": "a", "head": "b", "split": "dev",
                        "defects": [
                            { "file": "src/extract.ts", "lines": [15, 17], "severity": "major", "required": true }
                        ]
                    },
                    {
                        "id": "syn-119", "kind": "real", "base": "a", "head": "b", "split": "dev",
                        "defects": [
                            { "file": "src/schema.sql", "lines": [40, 48], "severity": "major", "required": true }
                        ]
                    },
                    {
                        "id": "syn-045", "kind": "real", "base": "a", "head": "b", "split": "dev",
                        "defects": [
                            { "file": "src/quota.ts", "lines": [10, 14], "severity": "major", "required": true }
                        ]
                    }
                ]
            })
            .to_string(),
        )
        .unwrap();
        let labels = load_labels(
            &json!({
                "cases": {
                    "syn-045": [
                        {
                            "file": "src/quota.ts", "lines": [10, 14], "verdict": "real",
                            "severity": "major", "recorded": 0, "titles": ["Quota reserve check"]
                        }
                    ]
                }
            })
            .to_string(),
        )
        .unwrap();

        let make_report =
            |id: &str, findings: &[(&str, &str, usize, &str, &str)]| -> ReviewReport {
                let list: Vec<_> = findings
                    .iter()
                    .map(|(fid, file, line, tier, title)| {
                        json!({
                            "id": fid, "tier": tier, "severity": "major", "title": title,
                            "file": file, "line": line, "failureScenario": "",
                            "consequence": "wrong_result", "trigger": "normal_use",
                            "origin": "introduced", "evidence": "", "rule": "",
                            "security": false, "reviewers": ["Claude"],
                            "corroborated": false, "grounded": true, "why": ""
                        })
                    })
                    .collect();
                serde_json::from_value(json!({
                    "schemaVersion": 2, "id": id, "worktree": "", "baseName": "main",
                    "base": "a", "head": "b", "createdAtMs": 0, "filesChanged": 1,
                    "additions": 4, "deletions": 1,
                    "reviewers": [
                        { "agent": "Claude", "summary": "", "reported": list.len() },
                        { "agent": "Codex", "summary": "", "reported": list.len() }
                    ],
                    "findings": list, "notes": []
                }))
                .unwrap()
            };

        let mut slots = BTreeMap::new();
        // syn-093: location-only Fix match via F2, plus another Fix finding F1.
        slots.insert(
            ("syn-093".to_owned(), 1),
            ReportSlot::Present(Box::new(make_report(
                "cr-093",
                &[
                    ("F1", "src/extract.ts", 60, "fix", "Unrelated clipping issue"),
                    ("F2", "src/extract.ts", 22, "fix", "Nearby clipping issue"),
                ],
            ))),
        );
        // syn-119: location-only Fix match via F2 (multi-path partial coverage).
        slots.insert(
            ("syn-119".to_owned(), 1),
            ReportSlot::Present(Box::new(make_report(
                "cr-119",
                &[("F2", "src/schema.sql", 42, "fix", "Missing event index")],
            ))),
        );
        // syn-045: named Fix match via F1, but no repair outcomes provided (missing evidence).
        slots.insert(
            ("syn-045".to_owned(), 1),
            ReportSlot::Present(Box::new(make_report(
                "cr-045",
                &[("F1", "src/quota.ts", 12, "fix", "Quota reserve check")],
            ))),
        );
        (cases, labels, slots)
    }

    #[test]
    fn links_separate_controls_partial_coverage_regressions_and_missing_evidence() {
        let (cases, labels, slots) = synthetic_case_and_reports();
        let (grades, summary) = eval::grade_slots(&cases, 1, &labels, &slots);
        let finding_ids = report_finding_id_map(&slots);

        let outcomes = load_repair_outcomes(
            &json!({
                "schemaVersion": 1,
                "outcomes": [
                    // syn-093: location-only Fix credit, valid controls, repair FAILED, no regressions
                    {
                        "caseId": "syn-093", "repeat": 1, "reportId": "cr-093",
                        "defectIndex": 0, "findingIds": ["F1", "F2"], "attemptId": "a1",
                        "baseline": "fail", "positiveControl": "pass",
                        "repair": "failed", "regressions": "none", "regressionCount": 0
                    },
                    // syn-119: partial multi-path coverage (1/2 paths), regression detected
                    {
                        "caseId": "syn-119", "repeat": 1, "reportId": "cr-119",
                        "defectIndex": 0, "findingIds": ["F2"], "attemptId": "a1",
                        "baseline": "fail", "positiveControl": "pass",
                        "repair": "partial", "pathsPassed": 1, "pathsTotal": 2,
                        "pathOutcomes": [
                            { "path": "event_delete", "status": "pass" },
                            { "path": "invocation_delete", "status": "fail" }
                        ],
                        "regressions": "detected", "regressionCount": 1
                    },
                    // syn-119 second attempt: missing positive control + missing regressions
                    {
                        "caseId": "syn-119", "repeat": 1, "reportId": "cr-119",
                        "defectIndex": 0, "findingIds": ["F2"], "attemptId": "a2",
                        "baseline": "fail", "positiveControl": "missing",
                        "repair": "verified", "regressions": "missing"
                    },
                    // Mismatched reportId -> isolated in unlinked, never silently joined
                    {
                        "caseId": "syn-093", "repeat": 1, "reportId": "cr-stale",
                        "defectIndex": 0, "findingIds": ["F2"], "attemptId": "stale",
                        "baseline": "fail", "positiveControl": "pass",
                        "repair": "verified", "regressions": "none"
                    },
                    // Unknown findingId -> isolated in unlinked
                    {
                        "caseId": "syn-093", "repeat": 1, "reportId": "cr-093",
                        "defectIndex": 0, "findingIds": ["F99"], "attemptId": "bad-fid",
                        "baseline": "fail", "positiveControl": "pass",
                        "repair": "verified", "regressions": "none"
                    }
                ]
            })
            .to_string(),
        )
        .unwrap();

        let linked =
            link_repair_outcomes(&grades, &summary.missing_reports, &finding_ids, &outcomes);
        assert_eq!(linked.summary.required_defects_total, 3);
        assert_eq!(linked.summary.defects_with_attempts, 2);
        assert_eq!(linked.summary.defects_missing_evidence, 1); // syn-045
        assert_eq!(linked.summary.unlinked_outcomes, 2);

        let t = linked.summary.totals;
        assert_eq!(t.attempts, 3);
        assert_eq!(t.baseline_failed, 3);
        assert_eq!(t.positive_control_passed, 2);
        assert_eq!(t.positive_control_missing_or_error, 1);
        assert_eq!(t.valid_controls, 2);
        // Attempt a2 was verified WITHOUT valid positive control -> separated!
        assert_eq!(t.verified, 1);
        assert_eq!(t.verified_with_valid_controls, 0);
        assert_eq!(t.partial, 1);
        assert_eq!(t.failed, 1);
        assert_eq!(t.regressions_none, 1);
        assert_eq!(t.regressions_detected, 1);
        assert_eq!(t.regressions_missing, 1);

        // Verify F1 vs F2 distinction on syn-093: F2 matched defect 0, F1 was another Fix finding.
        let d093 = linked.defects.iter().find(|d| d.case_id == "syn-093").unwrap();
        assert_eq!(d093.fix_credit, CreditStatus::LocationOnly);
        assert_eq!(d093.attempts[0].matched_defect_finding_ids, ["F2"]);
        assert_eq!(d093.attempts[0].other_report_finding_ids, ["F1"]);

        // Verify syn-045 is marked missing_evidence while keeping its Named Fix credit untouched.
        let d045 = linked.defects.iter().find(|d| d.case_id == "syn-045").unwrap();
        assert_eq!(d045.fix_credit, CreditStatus::Named);
        assert!(d045.missing_evidence);

        // Verify unlinked reasons are explicit.
        assert_eq!(
            linked.unlinked[0].reason,
            UnlinkReason::ReportIdMismatch {
                expected: "cr-093".to_owned(),
                actual: "cr-stale".to_owned()
            }
        );
        assert_eq!(
            linked.unlinked[1].reason,
            UnlinkReason::UnknownFindingIds { finding_ids: vec!["F99".to_owned()] }
        );

        let text = linked.text();
        assert!(text.contains("partial 1"), "{text}");
        assert!(text.contains("detected 1, missing 1"), "{text}");
        assert!(text.contains("Unlinked repair outcomes"), "{text}");
    }

    #[test]
    fn rejects_model_approval_and_contradictory_schema_inputs() {
        // Model approval must never silently grant executable repair credit.
        let err = load_repair_outcomes(
            &json!({
                "schemaVersion": 1,
                "outcomes": [{
                    "caseId": "syn-1", "repeat": 1, "defectIndex": 0,
                    "evidenceKind": "model_approval",
                    "baseline": "fail", "positiveControl": "pass",
                    "repair": "verified", "regressions": "none"
                }]
            })
            .to_string(),
        )
        .unwrap_err();
        assert!(err.contains("model_approval"), "{err}");

        // Wrong schema version rejected.
        let err = load_repair_outcomes(&json!({ "schemaVersion": 99, "outcomes": [] }).to_string())
            .unwrap_err();
        assert!(err.contains("schemaVersion"), "{err}");

        // Verified with only 1/2 paths passing rejected.
        let err = load_repair_outcomes(
            &json!({
                "schemaVersion": 1,
                "outcomes": [{
                    "caseId": "syn-1", "repeat": 1, "defectIndex": 0,
                    "repair": "verified", "pathsPassed": 1, "pathsTotal": 2
                }]
            })
            .to_string(),
        )
        .unwrap_err();
        assert!(err.contains("partial"), "{err}");

        // Regressions detected with count 0 rejected.
        let err = load_repair_outcomes(
            &json!({
                "schemaVersion": 1,
                "outcomes": [{
                    "caseId": "syn-1", "repeat": 1, "defectIndex": 0,
                    "regressions": "detected", "regressionCount": 0
                }]
            })
            .to_string(),
        )
        .unwrap_err();
        assert!(err.contains("regressionCount"), "{err}");

        // Duplicate attemptId rejected.
        let err = load_repair_outcomes(
            &json!({
                "schemaVersion": 1,
                "outcomes": [
                    { "caseId": "syn-1", "repeat": 1, "defectIndex": 0, "attemptId": "dup" },
                    { "caseId": "syn-1", "repeat": 1, "defectIndex": 0, "attemptId": "dup" }
                ]
            })
            .to_string(),
        )
        .unwrap_err();
        assert!(err.contains("duplicate attemptId"), "{err}");

        // Partial with all-failing pathOutcomes and omitted aggregate counts rejected.
        let err = load_repair_outcomes(
            &json!({
                "schemaVersion": 1,
                "outcomes": [{
                    "caseId": "syn-1", "repeat": 1, "defectIndex": 0,
                    "repair": "partial",
                    "pathOutcomes": [
                        { "path": "a", "status": "fail" },
                        { "path": "b", "status": "fail" }
                    ]
                }]
            })
            .to_string(),
        )
        .unwrap_err();
        assert!(err.contains("failed"), "{err}");

        // Partial with all-passing pathOutcomes and omitted aggregate counts rejected.
        let err = load_repair_outcomes(
            &json!({
                "schemaVersion": 1,
                "outcomes": [{
                    "caseId": "syn-1", "repeat": 1, "defectIndex": 0,
                    "repair": "partial",
                    "pathOutcomes": [
                        { "path": "a", "status": "pass" },
                        { "path": "b", "status": "pass" }
                    ]
                }]
            })
            .to_string(),
        )
        .unwrap_err();
        assert!(err.contains("verified"), "{err}");

        // Verified with 0/0 paths rejected; embedded newlines in caseId stay single-line.
        let err = load_repair_outcomes(
            &json!({
                "schemaVersion": 1,
                "outcomes": [{
                    "caseId": "syn-1\nsecond\rline", "repeat": 1, "defectIndex": 0,
                    "repair": "verified", "pathsPassed": 0, "pathsTotal": 0
                }]
            })
            .to_string(),
        )
        .unwrap_err();
        assert!(err.contains("pathsTotal 0"), "{err}");
        assert!(!err.contains('\n') && !err.contains('\r'), "{err:?}");
        assert!(err.contains("\\n") && err.contains("\\r"), "{err}");
    }

    #[test]
    fn stale_generation_attempt_placeholder_missing_and_empty_report_id_are_handled_strictly() {
        let (cases, labels, mut slots) = synthetic_case_and_reports();
        // Give syn-045 an empty report ID to verify explicit reportId mismatch fails closed.
        if let Some(ReportSlot::Present(report)) = slots.get_mut(&("syn-045".to_owned(), 1)) {
            report.id.clear();
        }
        let (grades, summary) = eval::grade_slots(&cases, 1, &labels, &slots);
        let finding_ids = report_finding_id_map(&slots);

        let outcomes = load_repair_outcomes(
            &json!({
                "schemaVersion": 1,
                "outcomes": [
                    // Stale generation and current generation share attemptId "attempt-1"
                    // with distinct reportIds: stale one isolates, current one links.
                    {
                        "caseId": "syn-093", "repeat": 1, "reportId": "cr-old",
                        "defectIndex": 0, "findingIds": ["F2"], "attemptId": "attempt-1",
                        "baseline": "fail", "positiveControl": "pass",
                        "repair": "verified", "regressions": "none"
                    },
                    {
                        "caseId": "syn-093", "repeat": 1, "reportId": "cr-093",
                        "defectIndex": 0, "findingIds": ["F2"], "attemptId": "attempt-1",
                        "baseline": "fail", "positiveControl": "pass",
                        "repair": "failed", "regressions": "none"
                    },
                    // Bare placeholder with all-missing statuses does not clear missingEvidence.
                    {
                        "caseId": "syn-119", "repeat": 1, "reportId": "cr-119",
                        "defectIndex": 0, "findingIds": ["F2"], "attemptId": "interrupted"
                    },
                    // Explicit reportId against empty saved report.id fails closed as mismatch.
                    {
                        "caseId": "syn-045", "repeat": 1, "reportId": "cr-other",
                        "defectIndex": 0, "findingIds": ["F1"], "attemptId": "a1",
                        "baseline": "fail", "positiveControl": "pass",
                        "repair": "verified", "regressions": "none"
                    }
                ]
            })
            .to_string(),
        )
        .unwrap();

        let linked =
            link_repair_outcomes(&grades, &summary.missing_reports, &finding_ids, &outcomes);
        let d093 = linked.defects.iter().find(|d| d.case_id == "syn-093").unwrap();
        assert_eq!(d093.attempts.len(), 1);
        assert_eq!(d093.attempts[0].repair, RepairStatus::Failed);
        assert!(!d093.missing_evidence);

        let d119 = linked.defects.iter().find(|d| d.case_id == "syn-119").unwrap();
        assert_eq!(d119.attempts.len(), 1);
        assert_eq!(d119.attempts[0].repair, RepairStatus::Missing);
        assert!(d119.missing_evidence);

        let d045 = linked.defects.iter().find(|d| d.case_id == "syn-045").unwrap();
        assert!(d045.attempts.is_empty());
        assert!(d045.missing_evidence);

        assert_eq!(linked.summary.defects_with_attempts, 1);
        assert_eq!(linked.summary.defects_missing_evidence, 2);
        assert_eq!(linked.summary.unlinked_outcomes, 2);
        assert!(linked.unlinked.iter().any(|u| {
            u.case_id == "syn-045"
                && u.reason
                    == UnlinkReason::ReportIdMismatch {
                        expected: String::new(),
                        actual: "cr-other".to_owned(),
                    }
        }));
    }
}
