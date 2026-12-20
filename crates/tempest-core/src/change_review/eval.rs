//! Measuring Change Review against changes whose defects are known.
//!
//! The cases are Limitless's review cases (`evals/review/cases.json` there):
//! a base and a head commit, the request the change was made for, and for a
//! `real` case the defects later found in it, each with a file and a line
//! range. A `clean` case has none that anyone found. This module reads the
//! cases and grades saved reports; `examples/review_eval.rs` runs the
//! reviews.
//!
//! What is measured is what the author would be shown:
//!
//! - of the defects that had to be found, how many are under Fix, how
//!   many are shown at all, and how many a reviewer reported even if the
//!   report then withheld it (the gap is what the filter costs);
//! - on clean changes, how often anything is under Fix (a false block)
//!   and how many findings are shown;
//! - across repeats of one case, whether the same defect gets the same
//!   severity.
//!
//! A finding that points at no recorded defect is not thereby wrong: the
//! cases record the serious defects and few of the small ones. So a second
//! file, of judgements made by reading the code, says what such a place turned
//! out to be, and every finding is counted by that and by where the report put
//! it. That keeps three things apart that one "false positive" figure merges:
//! a finding where there is no defect, a small defect rated as a serious one,
//! and a serious one rated too low. A finding nobody has judged is counted as
//! not judged, never as wrong.
//!
//! Where a finding points is also a poor test of whether it is a recorded
//! defect: reviewers often report a different problem on the same lines, and
//! counting those doubled the apparent recall. So a finding that has been
//! judged is a recorded defect only if its judgement says which one; only a
//! finding nobody judged is still matched by place.
//!
//! Cases marked `heldout` are never run: they exist to check a decision once
//! it is made, and anything tuned on them stops being a check.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{Finding, ReviewReport, Severity, Tier};

/// How far from a defect's lines a finding may point and still be it.
const LINE_SLACK: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CaseKind {
    /// Has defects that were found later.
    Real,
    /// None found, by anyone, since.
    Clean,
}

/// A defect known to be in a case's change.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct GoldDefect {
    pub file: String,
    /// First and last line, in the file as it is at the case's head.
    pub lines: (usize, usize),
    #[serde(default)]
    pub severity: String,
    /// Counts toward recall. Others are real but minor: finding one is
    /// neither required nor wrong.
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub summary: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct CaseInput {
    /// What the change was asked to do.
    #[serde(default)]
    pub prompt: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct EvalCase {
    pub id: String,
    pub kind: CaseKind,
    pub base: String,
    pub head: String,
    #[serde(default)]
    pub repo: String,
    /// `dev`, `heldout`, or none for the cases from before there were splits.
    #[serde(default)]
    pub split: Option<String>,
    #[serde(default)]
    pub input: CaseInput,
    #[serde(default)]
    pub defects: Vec<GoldDefect>,
}

impl EvalCase {
    pub fn held_out(&self) -> bool {
        self.split.as_deref() == Some("heldout")
    }

    /// As `--split` names it.
    pub fn split_name(&self) -> &str {
        self.split.as_deref().unwrap_or("legacy")
    }
}

/// What reading the code showed a claim to be.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Real,
    NotReal,
    /// The code does what is claimed; whether that is a defect is a matter
    /// of opinion.
    Debatable,
}

/// One claim about a case's change, judged.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Judgement {
    pub file: String,
    pub lines: (usize, usize),
    pub verdict: Verdict,
    /// `blocker`, `major`, `minor` or `nit`, for one that is real.
    #[serde(default)]
    pub severity: String,
    /// Whether the change brought it, rather than finding it there.
    #[serde(default = "yes")]
    pub introduced: bool,
    #[serde(default)]
    pub summary: String,
    /// The recorded defect this is, by its place in the case's list.
    #[serde(default)]
    pub recorded: Option<usize>,
    /// Titles of findings known to make this claim. Several claims can sit
    /// on the same lines, and only the words tell them apart.
    #[serde(default)]
    pub titles: Vec<String>,
}

fn yes() -> bool {
    true
}

/// Each case's judgements, by case id.
pub type Labels = BTreeMap<String, Vec<Judgement>>;

pub fn load_labels(text: &str) -> Result<Labels, String> {
    #[derive(Deserialize)]
    struct File {
        cases: Labels,
    }
    serde_json::from_str::<File>(text)
        .map(|file| file.cases)
        .map_err(|error| format!("Cannot read the judgements: {error}"))
}

/// What a finding turned out to be.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Truth {
    /// A blocker or a major defect the change brought.
    Serious,
    /// A minor one, or a nit.
    Small,
    /// Real, and there before the change.
    PreExisting,
    Debatable,
    NotADefect,
    /// Nobody has judged it, or the judgements where it points disagree and
    /// none names it.
    Unjudged,
}

impl Truth {
    pub const ALL: [Truth; 6] = [
        Truth::Serious,
        Truth::Small,
        Truth::PreExisting,
        Truth::Debatable,
        Truth::NotADefect,
        Truth::Unjudged,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Truth::Serious => "Serious defect",
            Truth::Small => "Small defect",
            Truth::PreExisting => "Real, not from the change",
            Truth::Debatable => "Judgement call",
            Truth::NotADefect => "Not a defect",
            Truth::Unjudged => "Not judged",
        }
    }
}

fn serious(severity: &str) -> bool {
    matches!(severity, "blocker" | "major")
}

impl Judgement {
    fn truth(&self) -> Truth {
        match self.verdict {
            Verdict::NotReal => Truth::NotADefect,
            Verdict::Debatable => Truth::Debatable,
            Verdict::Real if !self.introduced => Truth::PreExisting,
            Verdict::Real if serious(&self.severity) => Truth::Serious,
            Verdict::Real => Truth::Small,
        }
    }
}

fn near(finding: &Finding, file: &str, (first, last): (usize, usize)) -> bool {
    finding.file == file
        && finding.line > 0
        && finding.line + LINE_SLACK >= first
        && finding.line <= last + LINE_SLACK
}

/// The judgement that names `finding`, if one does.
fn named<'a>(judged: &'a [Judgement], finding: &Finding) -> Option<&'a Judgement> {
    judged.iter().find(|judgement| {
        judgement.file == finding.file && judgement.titles.contains(&finding.title)
    })
}

/// How a finding matched a recorded defect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchBasis {
    /// Matched via an explicit judgement naming `(file, title)` with
    /// `recorded == Some(index)`.
    Named,
    /// Unlabeled finding matched by file and line proximity (`LINE_SLACK`).
    /// Indicates match evidence only, never whether the unlabeled claim is
    /// right or wrong.
    LocationFallback,
}

/// Best match basis achieved for a single required defect at one visibility
/// level (`fix`, `shown`, or `reported`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreditStatus {
    /// At least one matching finding at this level matched by a named claim.
    Named,
    /// At least one matching finding at this level matched by location
    /// fallback, and none at this level matched by a named claim.
    LocationOnly,
    /// No matching finding at this level.
    #[default]
    Missed,
}

/// One finding in a report that matched a required defect.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DefectMatch {
    pub finding_id: String,
    pub tier: Tier,
    pub basis: MatchBasis,
    pub corroborated: bool,
}

/// Per-level credit evidence for one required defect.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LevelEvidence {
    pub status: CreditStatus,
    pub finding_ids: Vec<String>,
    pub named_finding_ids: Vec<String>,
    pub location_finding_ids: Vec<String>,
}

impl LevelEvidence {
    fn record(&mut self, finding_id: &str, basis: MatchBasis) {
        self.finding_ids.push(finding_id.to_owned());
        match basis {
            MatchBasis::Named => {
                self.named_finding_ids.push(finding_id.to_owned());
                self.status = CreditStatus::Named;
            }
            MatchBasis::LocationFallback => {
                self.location_finding_ids.push(finding_id.to_owned());
                if self.status == CreditStatus::Missed {
                    self.status = CreditStatus::LocationOnly;
                }
            }
        }
    }
}

/// Credit evidence for one required defect in one review.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RequiredDefectEvidence {
    /// 0-based index into `EvalCase::defects`.
    pub defect_index: usize,
    pub fix: LevelEvidence,
    pub shown: LevelEvidence,
    pub reported: LevelEvidence,
    /// Every matching finding across all tiers, in report order.
    pub matches: Vec<DefectMatch>,
}

/// Aggregate required-defect credit counts at one visibility level.
/// Every required defect is counted once: `named + location_only + missed == total`,
/// and `named + location_only` equals the historical matched total.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CreditCounts {
    pub named: usize,
    pub location_only: usize,
    pub missed: usize,
}

impl CreditCounts {
    pub fn record(&mut self, status: CreditStatus) {
        match status {
            CreditStatus::Named => self.named += 1,
            CreditStatus::LocationOnly => self.location_only += 1,
            CreditStatus::Missed => self.missed += 1,
        }
    }

    pub fn merge(&mut self, other: &CreditCounts) {
        self.named += other.named;
        self.location_only += other.location_only;
        self.missed += other.missed;
    }

    pub fn matched(&self) -> usize {
        self.named + self.location_only
    }

    pub fn total(&self) -> usize {
        self.named + self.location_only + self.missed
    }
}

/// Required-defect credit counts across Fix, shown (Fix or Ask), and reported (any tier).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CreditBreakdown {
    pub fix: CreditCounts,
    pub shown: CreditCounts,
    pub reported: CreditCounts,
}

impl CreditBreakdown {
    pub fn merge(&mut self, other: &CreditBreakdown) {
        self.fix.merge(&other.fix);
        self.shown.merge(&other.shown);
        self.reported.merge(&other.reported);
    }
}

/// Why an expected `(case_id, repeat)` report was not graded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MissingReportReason {
    NotFound,
    ReadError,
    ParseError,
}

impl MissingReportReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::ReadError => "read_error",
            Self::ParseError => "parse_error",
        }
    }
}

/// One expected `(case_id, repeat)` report that was missing or unreadable.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MissingReport {
    pub case_id: String,
    pub repeat: usize,
    pub clean: bool,
    pub required: usize,
    pub reason: MissingReportReason,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub detail: Option<String>,
}

/// Loaded status for one expected `(case_id, repeat)` report slot on disk.
#[derive(Clone, Debug)]
pub enum ReportSlot {
    Present(Box<ReviewReport>),
    Missing,
    ReadError(String),
    ParseError(String),
}

/// How `finding` matches the case's recorded defect number `index`, if at all:
/// by an explicit judgement naming `(file, title)` first, and otherwise (only
/// when no judgement names `(file, title)`) by where it points.
///
/// An explicit judgement naming `(file, title)` for a different defect (or no
/// recorded defect) returns `None`, blocking location fallback.
pub fn defect_match_basis(
    case: &EvalCase,
    judged: &[Judgement],
    finding: &Finding,
    index: usize,
) -> Option<MatchBasis> {
    match named(judged, finding) {
        Some(judgement) => (judgement.recorded == Some(index)).then_some(MatchBasis::Named),
        None => case
            .defects
            .get(index)
            .is_some_and(|defect| points_at(finding, defect))
            .then_some(MatchBasis::LocationFallback),
    }
}

/// Whether `finding` is the case's recorded defect number `index`: by what
/// its judgement says when it has been judged, and otherwise by where it
/// points.
pub fn is_defect(case: &EvalCase, judged: &[Judgement], finding: &Finding, index: usize) -> bool {
    defect_match_basis(case, judged, finding, index).is_some()
}

/// What `finding` turned out to be. A judgement that names its title
/// settles it. Otherwise the case's recorded defects and the judgements of a
/// place (those that name no finding) near where it points do, when they all
/// say the same.
pub fn truth_of(case: &EvalCase, judged: &[Judgement], finding: &Finding) -> Truth {
    if let Some(named) = named(judged, finding) {
        return match named.recorded.and_then(|index| case.defects.get(index)) {
            Some(defect) if serious(&defect.severity) => Truth::Serious,
            Some(_) => Truth::Small,
            None => named.truth(),
        };
    }
    let recorded = case
        .defects
        .iter()
        .filter(|defect| points_at(finding, defect))
        .map(|defect| if serious(&defect.severity) { Truth::Serious } else { Truth::Small });
    let judged = judged
        .iter()
        // One that names its findings speaks for those only.
        .filter(|judgement| judgement.titles.is_empty())
        .filter(|judgement| near(finding, &judgement.file, judgement.lines))
        .map(Judgement::truth);
    let mut said: Vec<Truth> = recorded.chain(judged).collect();
    said.sort();
    said.dedup();
    match said.as_slice() {
        [one] => *one,
        _ => Truth::Unjudged,
    }
}

/// Findings counted by what they turned out to be (in `Truth::ALL`'s order)
/// and by where the report put them (fix, ask, withheld).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outcomes(pub [[usize; 3]; 6]);

impl Outcomes {
    fn add(&mut self, truth: Truth, tier: Tier) {
        let column = match tier {
            Tier::Fix => 0,
            Tier::Ask => 1,
            Tier::FollowUp | Tier::Withheld => 2,
        };
        self.0[truth as usize][column] += 1;
    }

    fn merge(&mut self, other: &Outcomes) {
        for (row, theirs) in self.0.iter_mut().zip(other.0) {
            for (count, more) in row.iter_mut().zip(theirs) {
                *count += more;
            }
        }
    }

    /// `[fix, ask, withheld]` for one kind.
    pub fn of(&self, truth: Truth) -> [usize; 3] {
        self.0[truth as usize]
    }

    /// The table, and the three figures it is kept for: how much of the
    /// fix list is a defect the change brought, how much of it is no
    /// defect at all, and how many such defects the report keeps back.
    pub fn text(&self) -> String {
        let shown = |truth: Truth| self.of(truth)[0] + self.of(truth)[1];
        let all_shown: usize = Truth::ALL.iter().map(|truth| shown(*truth)).sum();
        let judged_shown = all_shown - shown(Truth::Unjudged);
        let mut lines = vec![
            format!(
                "Findings, by what they turned out to be ({judged_shown} of the {all_shown} shown are judged):"
            ),
            format!("  {:<27}{:>8}{:>8}{:>10}", "", "Fix", "Ask", "Withheld"),
        ];
        for truth in Truth::ALL {
            let [fix, ask, withheld] = self.of(truth);
            lines.push(format!("  {:<27}{fix:>8}{ask:>8}{withheld:>10}", truth.label()));
        }
        let small = self.of(Truth::Small);
        let serious = self.of(Truth::Serious);
        let genuine = [small[0] + serious[0], small[1] + serious[1], small[2] + serious[2]];
        let judged_fix: usize =
            Truth::ALL.iter().filter(|t| **t != Truth::Unjudged).map(|t| self.of(*t)[0]).sum();
        lines.push(format!(
            "  Under Fix and a defect the change brought:  {} of those under Fix that are judged",
            share(genuine[0], judged_fix)
        ));
        lines.push(format!(
            "  Under Fix where there is no defect:         {} of those under Fix that are judged",
            share(self.of(Truth::NotADefect)[0], judged_fix)
        ));
        lines.push(format!(
            "  Defects the change brought, not under Fix:  {} of those reported",
            share(genuine[1] + genuine[2], genuine.iter().sum())
        ));
        lines.join("\n")
    }
}

/// The cases in a cases file, held-out ones left out.
pub fn load_cases(text: &str) -> Result<Vec<EvalCase>, String> {
    #[derive(Deserialize)]
    struct File {
        cases: Vec<EvalCase>,
    }
    let file: File =
        serde_json::from_str(text).map_err(|error| format!("Cannot read the cases: {error}"))?;
    Ok(file.cases.into_iter().filter(|case| !case.held_out()).collect())
}

/// Whether a finding points at a defect: the same file, and a line within a
/// few of the defect's. A finding about a file as a whole points at nothing.
pub fn points_at(finding: &Finding, defect: &GoldDefect) -> bool {
    let (first, last) = defect.lines;
    finding.file == defect.file
        && finding.line > 0
        && finding.line + LINE_SLACK >= first
        && finding.line <= last + LINE_SLACK
}

/// One review of one case, graded.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CaseGrade {
    pub id: String,
    /// 1-based repeat index when graded as part of a multi-repeat run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repeat: Option<usize>,
    /// Stable report identifier from `ReviewReport::id`.
    pub report_id: String,
    pub clean: bool,
    /// Defects that had to be found.
    pub required: usize,
    /// Of those, how many are under Fix.
    pub found_fix: usize,
    /// How many are shown at all (to fix or to ask about).
    pub found_shown: usize,
    /// How many a reviewer reported, shown or withheld.
    pub found_reported: usize,
    /// Per-level breakdown of required-defect credit (`named`, `location_only`, `missed`).
    pub credit: CreditBreakdown,
    /// Per-required-defect credit evidence and matching finding IDs.
    pub required_defects: Vec<RequiredDefectEvidence>,
    pub fix: usize,
    pub shown: usize,
    /// Shown findings that point at no known defect, required or not. On a
    /// real case these are not known to be wrong, only not known to be right.
    pub shown_unmatched: usize,
    pub withheld: usize,
    /// How many reviewers did not finish.
    pub reviewers_failed: usize,
    pub outcomes: Outcomes,
    /// Findings a judgement names; the rest are matched to defects by place.
    pub named: usize,
    pub findings: usize,
}

pub fn grade(case: &EvalCase, judged: &[Judgement], report: &ReviewReport) -> CaseGrade {
    let mut outcomes = Outcomes::default();
    for finding in &report.findings {
        outcomes.add(truth_of(case, judged, finding), finding.tier);
    }
    let shown = |finding: &&Finding| matches!(finding.tier, Tier::Fix | Tier::Ask);
    let mut credit = CreditBreakdown::default();
    let mut required_defects = Vec::new();
    for (defect_index, defect) in case.defects.iter().enumerate() {
        if !defect.required {
            continue;
        }
        let mut evidence = RequiredDefectEvidence { defect_index, ..Default::default() };
        for finding in &report.findings {
            let Some(basis) = defect_match_basis(case, judged, finding, defect_index) else {
                continue;
            };
            match finding.tier {
                Tier::Fix => {
                    evidence.fix.record(&finding.id, basis);
                    evidence.shown.record(&finding.id, basis);
                    evidence.reported.record(&finding.id, basis);
                }
                Tier::Ask => {
                    evidence.shown.record(&finding.id, basis);
                    evidence.reported.record(&finding.id, basis);
                }
                Tier::FollowUp | Tier::Withheld => {
                    evidence.reported.record(&finding.id, basis);
                }
            }
            evidence.matches.push(DefectMatch {
                finding_id: finding.id.clone(),
                tier: finding.tier,
                basis,
                corroborated: finding.corroborated,
            });
        }
        credit.fix.record(evidence.fix.status);
        credit.shown.record(evidence.shown.status);
        credit.reported.record(evidence.reported.status);
        required_defects.push(evidence);
    }
    CaseGrade {
        id: case.id.clone(),
        repeat: None,
        report_id: report.id.clone(),
        clean: case.kind == CaseKind::Clean,
        required: required_defects.len(),
        found_fix: credit.fix.matched(),
        found_shown: credit.shown.matched(),
        found_reported: credit.reported.matched(),
        credit,
        required_defects,
        fix: report.in_tier(Tier::Fix).count(),
        shown: report.findings.iter().filter(shown).count(),
        shown_unmatched: report
            .findings
            .iter()
            .filter(shown)
            .filter(|finding| {
                !(0..case.defects.len()).any(|index| is_defect(case, judged, finding, index))
            })
            .count(),
        withheld: report.findings.iter().filter(|finding| !shown(finding)).count(),
        reviewers_failed: report.reviewers.iter().filter(|run| run.error.is_some()).count(),
        outcomes,
        named: report.findings.iter().filter(|f| named(judged, f).is_some()).count(),
        findings: report.findings.len(),
    }
}

/// Grade one saved report while preserving its 1-based repeat index.
pub fn grade_repeat(
    case: &EvalCase,
    repeat: usize,
    judged: &[Judgement],
    report: &ReviewReport,
) -> CaseGrade {
    let mut graded = grade(case, judged, report);
    graded.repeat = Some(repeat);
    graded
}

/// Whether repeats of one case gave the same defect the same severity:
/// `(pairs that agree, pairs compared)`, over every defect (required or not)
/// and every two repeats that both reported it.
pub fn severity_agreement(
    case: &EvalCase,
    judged: &[Judgement],
    repeats: &[ReviewReport],
) -> (usize, usize) {
    let mut agree = 0;
    let mut compared = 0;
    for index in 0..case.defects.len() {
        // The most severe finding a repeat has for the defect speaks for it.
        let given: Vec<Severity> = repeats
            .iter()
            .filter_map(|report| {
                report
                    .findings
                    .iter()
                    .filter(|finding| is_defect(case, judged, finding, index))
                    .map(|finding| finding.severity)
                    .max()
            })
            .collect();
        for (index, first) in given.iter().enumerate() {
            for second in &given[index + 1..] {
                compared += 1;
                agree += usize::from(first == second);
            }
        }
    }
    (agree, compared)
}

/// What a set of graded reviews comes to.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Summary {
    pub real_reviews: usize,
    pub clean_reviews: usize,
    pub required_defects: usize,
    pub found_fix: usize,
    pub found_shown: usize,
    pub found_reported: usize,
    /// Per-level required-defect credit counts across graded real reviews.
    pub credit: CreditBreakdown,
    /// Total expected `(case, repeat)` reviews (graded + missing).
    pub expected_reviews: usize,
    /// Expected reviews whose report was missing or unreadable.
    pub missing_reviews: usize,
    pub missing_real_reviews: usize,
    pub missing_clean_reviews: usize,
    /// Required defects in missing real reviews (kept separate from graded totals).
    pub missing_required_defects: usize,
    /// Expected `(case, repeat)` slots that were missing or unreadable.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing_reports: Vec<MissingReport>,
    /// Shown on real cases and pointing at no known defect.
    pub real_shown_unmatched: usize,
    pub real_shown: usize,
    /// Clean reviews with anything under Fix.
    pub clean_blocked: usize,
    pub clean_fix: usize,
    pub clean_shown: usize,
    pub clean_withheld: usize,
    /// Reviews in which a reviewer did not finish.
    pub half_reviews: usize,
    pub severity_pairs_agreeing: usize,
    pub severity_pairs: usize,
    /// Every finding of every review, clean cases and real ones together.
    pub outcomes: Outcomes,
    pub named: usize,
    pub findings: usize,
}

pub fn summarize(grades: &[CaseGrade], agreement: (usize, usize)) -> Summary {
    summarize_with_missing(grades, Vec::new(), agreement)
}

pub fn summarize_with_missing(
    grades: &[CaseGrade],
    missing_reports: Vec<MissingReport>,
    agreement: (usize, usize),
) -> Summary {
    let mut summary = Summary {
        severity_pairs_agreeing: agreement.0,
        severity_pairs: agreement.1,
        ..Default::default()
    };
    for grade in grades {
        summary.half_reviews += usize::from(grade.reviewers_failed > 0);
        summary.outcomes.merge(&grade.outcomes);
        summary.named += grade.named;
        summary.findings += grade.findings;
        if grade.clean {
            summary.clean_reviews += 1;
            summary.clean_blocked += usize::from(grade.fix > 0);
            summary.clean_fix += grade.fix;
            summary.clean_shown += grade.shown;
            summary.clean_withheld += grade.withheld;
        } else {
            summary.real_reviews += 1;
            summary.required_defects += grade.required;
            summary.found_fix += grade.found_fix;
            summary.found_shown += grade.found_shown;
            summary.found_reported += grade.found_reported;
            summary.credit.merge(&grade.credit);
            summary.real_shown += grade.shown;
            summary.real_shown_unmatched += grade.shown_unmatched;
        }
    }
    for missing in &missing_reports {
        summary.missing_reviews += 1;
        if missing.clean {
            summary.missing_clean_reviews += 1;
        } else {
            summary.missing_real_reviews += 1;
            summary.missing_required_defects += missing.required;
        }
    }
    summary.expected_reviews =
        summary.real_reviews + summary.clean_reviews + summary.missing_reviews;
    summary.missing_reports = missing_reports;
    summary
}

fn credit_text(counts: CreditCounts) -> String {
    format!(
        "[named {}, location-only {}, missed {}]",
        counts.named, counts.location_only, counts.missed
    )
}

fn share(part: usize, whole: usize) -> String {
    if whole == 0 {
        return "n/a".to_owned();
    }
    format!("{part}/{whole} ({:.0}%)", part as f64 * 100.0 / whole as f64)
}

fn each(total: usize, reviews: usize) -> String {
    if reviews == 0 {
        return "n/a".to_owned();
    }
    format!("{:.1} per review ({total} in {reviews})", total as f64 / reviews as f64)
}

impl Summary {
    /// The figures as a person reads them.
    pub fn text(&self) -> String {
        let mut lines = vec![
            format!(
                "{} of {} findings are matched to recorded defects by what they claim, the rest by where they point.",
                self.named, self.findings
            ),
            format!("Changes with known defects: {} reviews", self.real_reviews),
            format!(
                "  Required defects under Fix:        {}  {}",
                share(self.found_fix, self.required_defects),
                credit_text(self.credit.fix)
            ),
            format!(
                "  Required defects shown at all:     {}  {}",
                share(self.found_shown, self.required_defects),
                credit_text(self.credit.shown)
            ),
            format!(
                "  Required defects reported at all:  {}  {}",
                share(self.found_reported, self.required_defects),
                credit_text(self.credit.reported)
            ),
            format!(
                "  Shown, at no known defect:         {}",
                each(self.real_shown_unmatched, self.real_reviews)
            ),
            format!("Clean changes: {} reviews", self.clean_reviews),
            format!(
                "  Reviews with anything under Fix:   {}",
                share(self.clean_blocked, self.clean_reviews)
            ),
            format!(
                "  Findings shown:                    {}",
                each(self.clean_shown, self.clean_reviews)
            ),
            format!(
                "  Findings withheld:                 {}",
                each(self.clean_withheld, self.clean_reviews)
            ),
            format!(
                "Same severity for the same defect across repeats: {}",
                share(self.severity_pairs_agreeing, self.severity_pairs)
            ),
            self.outcomes.text(),
        ];
        if self.credit.fix.location_only > 0
            || self.credit.shown.location_only > 0
            || self.credit.reported.location_only > 0
        {
            lines.push(
                "Note: location-only credit reflects unlabeled findings matched by line proximity; it indicates match basis, not whether an unlabeled finding is right or wrong."
                    .to_owned(),
            );
        }
        if self.missing_reviews > 0 {
            lines.push(format!(
                "Missing coverage: {} of {} expected reviews missing ({} real covering {} required defects, {} clean).",
                self.missing_reviews,
                self.expected_reviews,
                self.missing_real_reviews,
                self.missing_required_defects,
                self.missing_clean_reviews
            ));
        }
        if self.half_reviews > 0 {
            lines.push(format!(
                "{} reviews had a reviewer that did not finish; nothing in them was found by both.",
                self.half_reviews
            ));
        }
        lines.join("\n")
    }
}

/// Grade saved reports: `reports` holds each case's repeats, `labels` the
/// judgements there are (none is fine: findings then count as not judged
/// unless they point at a recorded defect).
pub fn grade_all(
    cases: &[EvalCase],
    labels: &Labels,
    reports: &BTreeMap<String, Vec<ReviewReport>>,
) -> (Vec<CaseGrade>, Summary) {
    let mut grades = Vec::new();
    let mut agreement = (0, 0);
    for case in cases {
        let Some(repeats) = reports.get(&case.id) else { continue };
        let judged = labels.get(&case.id).map_or(&[][..], Vec::as_slice);
        grades.extend(
            repeats
                .iter()
                .enumerate()
                .map(|(index, report)| grade_repeat(case, index + 1, judged, report)),
        );
        let (agree, compared) = severity_agreement(case, judged, repeats);
        agreement = (agreement.0 + agree, agreement.1 + compared);
    }
    let summary = summarize(&grades, agreement);
    (grades, summary)
}

/// Classify a JSON parse error without copying raw report text (such as an
/// unknown enum variant string) into stdout or `summary.json`.
fn classify_report_parse_error(error: &serde_json::Error) -> String {
    let kind = match error.classify() {
        serde_json::error::Category::Io => "I/O error",
        serde_json::error::Category::Syntax => "invalid JSON syntax",
        serde_json::error::Category::Data => "invalid report schema",
        serde_json::error::Category::Eof => "unexpected end of JSON",
    };
    format!("{kind} at line {} column {}", error.line(), error.column())
}

/// Load saved reports for each expected `(case.id, repeat)` slot from
/// `reports_dir/{case_id}.{repeat}.json`, recording missing and unreadable
/// files explicitly rather than silently dropping them.
pub fn load_report_slots(
    reports_dir: &Path,
    cases: &[EvalCase],
    repeats: usize,
) -> BTreeMap<(String, usize), ReportSlot> {
    let mut slots = BTreeMap::new();
    for case in cases {
        for repeat in 1..=repeats {
            let path = reports_dir.join(format!("{}.{repeat}.json", case.id));
            let slot = match std::fs::read(&path) {
                Ok(bytes) => match serde_json::from_slice::<ReviewReport>(&bytes) {
                    Ok(report) => ReportSlot::Present(Box::new(report)),
                    Err(error) => ReportSlot::ParseError(classify_report_parse_error(&error)),
                },
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => ReportSlot::Missing,
                Err(error) => ReportSlot::ReadError(error.kind().to_string()),
            };
            slots.insert((case.id.clone(), repeat), slot);
        }
    }
    slots
}

/// Grade expected `(case, repeat)` slots while keeping repeat identity intact
/// and flagging missing or unreadable reports separately in [`Summary`].
pub fn grade_slots(
    cases: &[EvalCase],
    repeats: usize,
    labels: &Labels,
    slots: &BTreeMap<(String, usize), ReportSlot>,
) -> (Vec<CaseGrade>, Summary) {
    let mut grades = Vec::new();
    let mut missing = Vec::new();
    let mut agreement = (0, 0);
    for case in cases {
        let judged = labels.get(&case.id).map_or(&[][..], Vec::as_slice);
        let required = case.defects.iter().filter(|defect| defect.required).count();
        let clean = case.kind == CaseKind::Clean;
        let mut present = Vec::new();
        for repeat in 1..=repeats {
            match slots.get(&(case.id.clone(), repeat)) {
                Some(ReportSlot::Present(report)) => {
                    grades.push(grade_repeat(case, repeat, judged, report));
                    present.push((**report).clone());
                }
                None | Some(ReportSlot::Missing) => {
                    missing.push(MissingReport {
                        case_id: case.id.clone(),
                        repeat,
                        clean,
                        required,
                        reason: MissingReportReason::NotFound,
                        detail: None,
                    });
                }
                Some(ReportSlot::ReadError(detail)) => {
                    missing.push(MissingReport {
                        case_id: case.id.clone(),
                        repeat,
                        clean,
                        required,
                        reason: MissingReportReason::ReadError,
                        detail: Some(detail.clone()),
                    });
                }
                Some(ReportSlot::ParseError(detail)) => {
                    missing.push(MissingReport {
                        case_id: case.id.clone(),
                        repeat,
                        clean,
                        required,
                        reason: MissingReportReason::ParseError,
                        detail: Some(detail.clone()),
                    });
                }
            }
        }
        if present.len() >= 2 {
            let (agree, compared) = severity_agreement(case, judged, &present);
            agreement = (agreement.0 + agree, agreement.1 + compared);
        }
    }
    let summary = summarize_with_missing(&grades, missing, agreement);
    (grades, summary)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn cases() -> Vec<EvalCase> {
        load_cases(
            &json!({
                "notes": "ignored",
                "cases": [
                    {
                        "id": "real-1", "kind": "real", "base": "b", "head": "h", "split": "dev",
                        "input": { "prompt": "Do it.", "spec": {} },
                        "defects": [
                            { "file": "src/a.rs", "lines": [20, 24], "severity": "major", "required": true },
                            { "file": "src/b.rs", "lines": [7, 7], "severity": "major", "required": true },
                            { "file": "src/a.rs", "lines": [90, 95], "severity": "minor", "required": false },
                        ],
                    },
                    { "id": "clean-1", "kind": "clean", "base": "b", "head": "h" },
                    { "id": "held-1", "kind": "clean", "base": "b", "head": "h", "split": "heldout" },
                ],
            })
            .to_string(),
        )
        .unwrap()
    }

    fn report(findings: &[(&str, usize, &str, &str)]) -> ReviewReport {
        let findings: Vec<Value> = findings
            .iter()
            .map(|(file, line, tier, severity)| {
                json!({
                    "id": "F", "tier": tier, "severity": severity, "title": "", "file": file,
                    "line": line, "failureScenario": "", "consequence": "crash",
                    "trigger": "normal_use", "origin": "introduced", "evidence": "", "rule": "",
                    "security": false, "reviewers": [], "corroborated": false, "grounded": false,
                    "why": "",
                })
            })
            .collect();
        serde_json::from_value(json!({
            "schemaVersion": 1, "id": "cr", "worktree": "", "baseName": "", "base": "", "head": "",
            "createdAtMs": 0, "filesChanged": 0, "additions": 0, "deletions": 0,
            "reviewers": [
                { "agent": "Claude", "summary": "", "reported": 0 },
                { "agent": "Codex", "summary": "", "reported": 0, "error": "quota" },
            ],
            "findings": findings, "notes": [],
        }))
        .unwrap()
    }

    #[test]
    fn held_out_cases_are_never_loaded() {
        let cases = cases();
        let ids: Vec<&str> = cases.iter().map(|case| case.id.as_str()).collect();
        assert_eq!(ids, ["real-1", "clean-1"]);
        assert_eq!((cases[0].split_name(), cases[1].split_name()), ("dev", "legacy"));
        assert_eq!(cases[0].input.prompt, "Do it.");
        assert!(load_cases("[]").is_err());
    }

    #[test]
    fn a_finding_is_a_defect_when_it_points_near_its_lines() {
        let cases = cases();
        let case = &cases[0];
        let review = report(&[
            // Five lines before the first defect: it.
            ("src/a.rs", 15, "fix", "major"),
            // Six after the second: not it. Shown, and at nothing known.
            ("src/b.rs", 13, "ask", "major"),
            // The second, but withheld.
            ("src/b.rs", 7, "withheld", "minor"),
            // The optional one: not required, and not unmatched either.
            ("src/a.rs", 92, "ask", "major"),
            // About the file as a whole: points at nothing.
            ("src/a.rs", 0, "ask", "major"),
        ]);
        let graded = grade(case, &[], &review);
        assert_eq!(
            (graded.required, graded.found_fix, graded.found_shown, graded.found_reported),
            (2, 1, 1, 2)
        );
        assert_eq!((graded.fix, graded.shown, graded.withheld), (1, 4, 1));
        assert_eq!(graded.shown_unmatched, 2);
        assert_eq!(graded.reviewers_failed, 1);
    }

    #[test]
    fn a_wrong_finding_and_a_wrong_rating_are_counted_apart() {
        let cases = cases();
        let labels = load_labels(
            &json!({ "cases": { "clean-1": [
                { "file": "x.rs", "lines": [10, 12], "verdict": "real", "severity": "minor" },
                { "file": "x.rs", "lines": [40, 40], "verdict": "not_real" },
                { "file": "x.rs", "lines": [70, 70], "verdict": "real", "severity": "major",
                  "introduced": false },
                // Two claims on the same lines: only a title tells them apart.
                { "file": "y.rs", "lines": [5, 5], "verdict": "debatable" },
                { "file": "w.rs", "lines": [5, 5], "verdict": "debatable" },
                { "file": "w.rs", "lines": [6, 6], "verdict": "not_real" },
                { "file": "y.rs", "lines": [5, 5], "verdict": "real", "severity": "nit",
                  "titles": ["Named"] },
            ] } })
            .to_string(),
        )
        .unwrap();
        let mut review = report(&[
            // A small defect, rated too high.
            ("x.rs", 11, "fix", "major"),
            // The same one, shown lower, and once withheld.
            ("x.rs", 12, "ask", "major"),
            ("x.rs", 10, "withheld", "minor"),
            // Nothing is wrong here.
            ("x.rs", 40, "ask", "major"),
            // Real, and older than the change.
            ("x.rs", 70, "fix", "major"),
            // Two judgements of this place disagree and none names it.
            ("w.rs", 5, "ask", "major"),
            // Only the judgement of the place applies: the other names its finding.
            ("y.rs", 5, "ask", "major"),
            // One names this.
            ("y.rs", 6, "ask", "major"),
            // Nobody looked.
            ("z.rs", 1, "fix", "major"),
        ]);
        review.findings[7].title = "Named".to_owned();
        let graded = grade(&cases[1], &labels["clean-1"], &review);
        assert_eq!(graded.outcomes.of(Truth::Small), [1, 2, 1]);
        assert_eq!(graded.outcomes.of(Truth::NotADefect), [0, 1, 0]);
        assert_eq!(graded.outcomes.of(Truth::PreExisting), [1, 0, 0]);
        assert_eq!(graded.outcomes.of(Truth::Debatable), [0, 1, 0]);
        assert_eq!(graded.outcomes.of(Truth::Unjudged), [1, 1, 0]);

        // A judged finding is a recorded defect only if its judgement says so.
        let labels = load_labels(
            &json!({ "cases": { "real-1": [
                { "file": "src/a.rs", "lines": [21, 21], "verdict": "real", "severity": "minor",
                  "titles": ["Beside it"] },
                { "file": "src/b.rs", "lines": [40, 40], "verdict": "real", "severity": "minor",
                  "recorded": 1, "titles": ["Far from it"] },
            ] } })
            .to_string(),
        )
        .unwrap();
        let mut by_claim = report(&[
            // On the first defect's lines, and about something else.
            ("src/a.rs", 21, "fix", "major"),
            // Nowhere near the second defect's lines, and it.
            ("src/b.rs", 40, "ask", "major"),
        ]);
        by_claim.findings[0].title = "Beside it".to_owned();
        by_claim.findings[1].title = "Far from it".to_owned();
        let by_claim = grade(&cases[0], &labels["real-1"], &by_claim);
        assert_eq!((by_claim.found_fix, by_claim.found_shown), (0, 1));
        assert_eq!(by_claim.shown_unmatched, 1);
        assert_eq!((by_claim.named, by_claim.findings), (2, 2));
        // The recorded defect's severity speaks, not the judgement's.
        assert_eq!(by_claim.outcomes.of(Truth::Serious), [0, 1, 0]);
        assert_eq!(by_claim.outcomes.of(Truth::Small), [1, 0, 0]);

        // A recorded defect is a judgement too, by its severity.
        let real = report(&[
            ("src/a.rs", 21, "ask", "major"),
            ("src/b.rs", 7, "withheld", "minor"),
            ("src/a.rs", 92, "fix", "major"),
        ]);
        let real = grade(&cases[0], &[], &real);
        assert_eq!(real.outcomes.of(Truth::Serious), [0, 1, 1]);
        assert_eq!(real.outcomes.of(Truth::Small), [1, 0, 0]);

        let summary = summarize(&[graded, real], (0, 0));
        let text = summary.text();
        assert!(text.contains("(8 of the 10 shown are judged)"), "{text}");
        assert!(text.contains("Under Fix and a defect the change brought:  2/3 (67%)"), "{text}");
        assert!(text.contains("Under Fix where there is no defect:         0/3 (0%)"), "{text}");
        assert!(text.contains("Defects the change brought, not under Fix:  5/7 (71%)"), "{text}");
    }

    #[test]
    fn the_summary_keeps_clean_and_real_apart() {
        let cases = cases();
        let mut reports = BTreeMap::new();
        reports.insert(
            "real-1".to_owned(),
            vec![
                report(&[("src/a.rs", 20, "fix", "major"), ("src/b.rs", 7, "withheld", "minor")]),
                report(&[("src/a.rs", 22, "ask", "blocker"), ("src/b.rs", 7, "withheld", "minor")]),
                report(&[("src/a.rs", 21, "fix", "major")]),
            ],
        );
        reports.insert(
            "clean-1".to_owned(),
            vec![report(&[("x.rs", 1, "fix", "major")]), report(&[("x.rs", 1, "withheld", "nit")])],
        );
        let (grades, summary) = grade_all(&cases, &Labels::new(), &reports);
        assert_eq!(grades.len(), 5);
        assert_eq!((summary.real_reviews, summary.clean_reviews), (3, 2));
        assert_eq!(
            (
                summary.required_defects,
                summary.found_fix,
                summary.found_shown,
                summary.found_reported
            ),
            (6, 2, 3, 5)
        );
        assert_eq!((summary.clean_blocked, summary.clean_shown, summary.clean_withheld), (1, 1, 1));
        // The first defect: major, blocker, major gives one agreeing pair in
        // three. The second: minor twice gives one in one.
        assert_eq!((summary.severity_pairs_agreeing, summary.severity_pairs), (2, 4));
        let text = summary.text();
        assert!(text.contains("Required defects under Fix:        2/6 (33%)"), "{text}");
        assert!(text.contains("Reviews with anything under Fix:   1/2 (50%)"), "{text}");
        assert!(
            text.contains("Findings shown:                    0.5 per review (1 in 2)"),
            "{text}"
        );
        assert!(text.contains("across repeats: 2/4 (50%)"), "{text}");
        assert!(text.contains("5 reviews had a reviewer that did not finish"), "{text}");
    }

    fn titled_report(id: &str, findings: &[(&str, &str, usize, &str, &str, bool)]) -> ReviewReport {
        let findings: Vec<Value> = findings
            .iter()
            .map(|(fid, file, line, tier, title, corroborated)| {
                json!({
                    "id": fid, "tier": tier, "severity": "major", "title": title, "file": file,
                    "line": line, "failureScenario": "", "consequence": "wrong_result",
                    "trigger": "normal_use", "origin": "introduced", "evidence": "", "rule": "",
                    "security": false, "reviewers": ["Claude"], "corroborated": corroborated,
                    "grounded": true, "why": "",
                })
            })
            .collect();
        serde_json::from_value(json!({
            "schemaVersion": 1, "id": id, "worktree": "", "baseName": "main", "base": "b",
            "head": "h", "createdAtMs": 0, "filesChanged": 1, "additions": 5, "deletions": 1,
            "reviewers": [
                { "agent": "Claude", "summary": "", "reported": findings.len() },
                { "agent": "Codex", "summary": "", "reported": findings.len() },
            ],
            "findings": findings, "notes": [],
        }))
        .unwrap()
    }

    #[test]
    fn named_in_ask_with_nearby_fix_is_location_only_at_fix_and_named_broader() {
        let cases = cases();
        let case = &cases[0]; // real-1: defect 0 at src/a.rs:20-24, defect 1 at src/b.rs:7-7
        let labels = load_labels(
            &json!({ "cases": { "real-1": [
                {
                    "file": "src/a.rs", "lines": [20, 24], "verdict": "real", "severity": "major",
                    "recorded": 0, "titles": ["Exact defect zero"]
                }
            ] } })
            .to_string(),
        )
        .unwrap();
        let review = titled_report(
            "cr-precedence",
            &[
                // Unlabeled nearby Fix finding (5 lines after line 24 -> line 29)
                ("F1", "src/a.rs", 29, "fix", "Unlabeled nearby fix", false),
                // Named Ask finding for defect 0 (even far from lines 20-24)
                ("F2", "src/a.rs", 60, "ask", "Exact defect zero", true),
            ],
        );
        let graded = grade(case, &labels["real-1"], &review);
        // Historical totals unchanged: defect 0 matched at Fix, Shown, Reported; defect 1 missed.
        assert_eq!((graded.found_fix, graded.found_shown, graded.found_reported), (1, 1, 1));
        assert_eq!(graded.report_id, "cr-precedence");
        assert_eq!(graded.credit.fix, CreditCounts { named: 0, location_only: 1, missed: 1 });
        assert_eq!(graded.credit.shown, CreditCounts { named: 1, location_only: 0, missed: 1 });
        assert_eq!(graded.credit.reported, CreditCounts { named: 1, location_only: 0, missed: 1 });

        let d0 = &graded.required_defects[0];
        assert_eq!(d0.defect_index, 0);
        assert_eq!(d0.fix.status, CreditStatus::LocationOnly);
        assert_eq!(d0.fix.finding_ids, ["F1"]);
        assert_eq!(d0.fix.named_finding_ids, Vec::<String>::new());
        assert_eq!(d0.fix.location_finding_ids, ["F1"]);

        assert_eq!(d0.shown.status, CreditStatus::Named);
        assert_eq!(d0.shown.finding_ids, ["F1", "F2"]);
        assert_eq!(d0.shown.named_finding_ids, ["F2"]);
        assert_eq!(d0.shown.location_finding_ids, ["F1"]);

        assert_eq!(d0.reported.status, CreditStatus::Named);
        assert_eq!(d0.reported.finding_ids, ["F1", "F2"]);
        assert_eq!(
            d0.matches,
            vec![
                DefectMatch {
                    finding_id: "F1".to_owned(),
                    tier: Tier::Fix,
                    basis: MatchBasis::LocationFallback,
                    corroborated: false,
                },
                DefectMatch {
                    finding_id: "F2".to_owned(),
                    tier: Tier::Ask,
                    basis: MatchBasis::Named,
                    corroborated: true,
                },
            ]
        );
    }

    #[test]
    fn duplicate_fix_findings_count_once_and_named_takes_precedence_and_different_label_blocks() {
        let cases = cases();
        let case = &cases[0];
        let labels = load_labels(
            &json!({ "cases": { "real-1": [
                {
                    "file": "src/a.rs", "lines": [20, 24], "verdict": "real", "severity": "major",
                    "recorded": 0, "titles": ["Named defect zero"]
                },
                // Explicit label for a DIFFERENT defect (optional defect 2) on defect 1's line:
                // must block location credit for defect 1.
                {
                    "file": "src/b.rs", "lines": [7, 7], "verdict": "real", "severity": "minor",
                    "recorded": 2, "titles": ["Other defect on b7"]
                },
                // Explicit label with recorded: None on defect 1's line: also blocks location credit.
                {
                    "file": "src/b.rs", "lines": [7, 7], "verdict": "not_real",
                    "titles": ["False alarm on b7"]
                },
            ] } })
            .to_string(),
        )
        .unwrap();

        // Two nearby unlabeled Fix findings for defect 0 count once as location_only.
        let dup_loc = titled_report(
            "cr-dup-loc",
            &[
                ("F1", "src/a.rs", 20, "fix", "Unlabeled one", true),
                ("F2", "src/a.rs", 24, "fix", "Unlabeled two", false),
                // Explicitly labeled as a different defect or non-defect on src/b.rs:7
                ("F3", "src/b.rs", 7, "fix", "Other defect on b7", false),
                ("F4", "src/b.rs", 7, "fix", "False alarm on b7", false),
            ],
        );
        let graded = grade(case, &labels["real-1"], &dup_loc);
        assert_eq!((graded.found_fix, graded.found_shown, graded.found_reported), (1, 1, 1));
        assert_eq!(graded.credit.fix, CreditCounts { named: 0, location_only: 1, missed: 1 });
        assert_eq!(graded.required_defects[0].fix.finding_ids, ["F1", "F2"]);
        assert_eq!(graded.required_defects[1].reported.status, CreditStatus::Missed);
        assert!(graded.required_defects[1].matches.is_empty());

        // Location fallback + named both under Fix: counted once, preferring named.
        let mixed_fix = titled_report(
            "cr-mixed-fix",
            &[
                ("F1", "src/a.rs", 20, "fix", "Unlabeled one", false),
                ("F2", "src/a.rs", 22, "fix", "Named defect zero", true),
                // FollowUp counts only under reported, not fix or shown.
                ("F3", "src/b.rs", 7, "follow_up", "Unlabeled follow-up on b", false),
            ],
        );
        let graded = grade(case, &labels["real-1"], &mixed_fix);
        assert_eq!((graded.found_fix, graded.found_shown, graded.found_reported), (1, 1, 2));
        assert_eq!(graded.credit.fix, CreditCounts { named: 1, location_only: 0, missed: 1 });
        assert_eq!(graded.credit.shown, CreditCounts { named: 1, location_only: 0, missed: 1 });
        assert_eq!(graded.credit.reported, CreditCounts { named: 1, location_only: 1, missed: 0 });
        assert_eq!(graded.required_defects[0].fix.named_finding_ids, ["F2"]);
        assert_eq!(graded.required_defects[0].fix.location_finding_ids, ["F1"]);
        assert_eq!(graded.required_defects[1].fix.status, CreditStatus::Missed);
        assert_eq!(graded.required_defects[1].shown.status, CreditStatus::Missed);
        assert_eq!(graded.required_defects[1].reported.status, CreditStatus::LocationOnly);
        assert_eq!(graded.required_defects[1].reported.finding_ids, ["F3"]);
    }

    #[test]
    fn synthetic_regression_fixtures_match_archived_and_fresh_credit_tables() {
        // Synthetic 17-review fixture matching the exact shape of the archived table:
        // 16 required defects across real cases (plus clean cases to make 17 reviews):
        // Fix: 5 named, 1 location-only, 10 missed
        // Shown: 10 named, 1 location-only, 5 missed
        // Reported: 13 named, 1 location-only, 2 missed
        let mut archive_cases = Vec::new();
        let mut archive_labels = Labels::new();
        let mut archive_slots = BTreeMap::new();

        // Helper to push a synthetic real case with 1 or 2 required defects and findings.
        #[allow(clippy::type_complexity)]
        let specs: &[(&str, usize, &[(&str, usize, &str, bool)])] = &[
            // (case_id, req_count, &[(fid, defect_idx, tier, named)])
            ("syn-a01", 1, &[("F8", 0, "ask", true)]),
            (
                "syn-a02",
                2,
                &[
                    ("F8", 0, "ask", true),
                    ("F13", 0, "withheld", false),
                    ("F1", 1, "fix", true),
                    ("F5", 1, "ask", true),
                    ("F14", 1, "withheld", false),
                ],
            ),
            ("syn-a03", 2, &[("F24", 0, "ask", true), ("F1", 1, "fix", true)]),
            ("syn-a04", 1, &[("F9", 0, "fix", true)]),
            ("syn-a05", 2, &[("F28", 0, "withheld", true), ("F30", 1, "withheld", true)]),
            ("syn-a06", 1, &[("F16", 0, "fix", true)]),
            ("syn-a07", 1, &[("F1", 0, "ask", true), ("F3", 0, "withheld", false)]),
            ("syn-a08", 1, &[("F5", 0, "fix", false)]), // single location-only credit
            ("syn-a09", 1, &[("F21", 0, "withheld", true)]),
            (
                "syn-a10",
                2,
                &[("F10", 0, "ask", true), ("F2", 1, "fix", true), ("F3", 1, "fix", true)],
            ),
            ("syn-a11", 2, &[]), // both required defects missed
        ];
        for (case_id, req_count, matches) in specs {
            let defects: Vec<GoldDefect> = (0..*req_count)
                .map(|i| GoldDefect {
                    file: format!("src/f{i}.rs"),
                    lines: (10 + i * 20, 12 + i * 20),
                    severity: "major".to_owned(),
                    required: true,
                    summary: String::new(),
                })
                .collect();
            let mut judged = Vec::new();
            let mut findings = Vec::new();
            for (fid, defect_idx, tier, is_named) in *matches {
                let file = format!("src/f{defect_idx}.rs");
                let line = 10 + defect_idx * 20;
                let title = if *is_named {
                    let t = format!("named-{case_id}-{fid}");
                    judged.push(Judgement {
                        file: file.clone(),
                        lines: (line, line),
                        verdict: Verdict::Real,
                        severity: "major".to_owned(),
                        introduced: true,
                        summary: String::new(),
                        recorded: Some(*defect_idx),
                        titles: vec![t.clone()],
                    });
                    t
                } else {
                    format!("unlabeled-{case_id}-{fid}")
                };
                findings.push((*fid, file, line, *tier, title));
            }
            archive_cases.push(EvalCase {
                id: (*case_id).to_owned(),
                kind: CaseKind::Real,
                base: "a".to_owned(),
                head: "b".to_owned(),
                repo: String::new(),
                split: Some("dev".to_owned()),
                input: CaseInput::default(),
                defects,
            });
            archive_labels.insert((*case_id).to_owned(), judged);
            let refs: Vec<(&str, &str, usize, &str, &str, bool)> = findings
                .iter()
                .map(|(fid, file, line, tier, title)| {
                    (*fid, file.as_str(), *line, *tier, title.as_str(), false)
                })
                .collect();
            archive_slots.insert(
                ((*case_id).to_owned(), 1),
                ReportSlot::Present(Box::new(titled_report(&format!("rep-{case_id}"), &refs))),
            );
        }
        // 6 clean cases to make 17 reviews total.
        for i in 0..6 {
            let id = format!("syn-clean-{i}");
            archive_cases.push(EvalCase {
                id: id.clone(),
                kind: CaseKind::Clean,
                base: "a".to_owned(),
                head: "b".to_owned(),
                repo: String::new(),
                split: Some("dev".to_owned()),
                input: CaseInput::default(),
                defects: Vec::new(),
            });
            archive_slots.insert(
                (id.clone(), 1),
                ReportSlot::Present(Box::new(titled_report(&format!("rep-{id}"), &[]))),
            );
        }
        let (grades, summary) = grade_slots(&archive_cases, 1, &archive_labels, &archive_slots);
        assert_eq!(grades.len(), 17);
        assert_eq!(summary.required_defects, 16);
        assert_eq!(summary.credit.fix, CreditCounts { named: 5, location_only: 1, missed: 10 });
        assert_eq!(summary.credit.shown, CreditCounts { named: 10, location_only: 1, missed: 5 });
        assert_eq!(
            summary.credit.reported,
            CreditCounts { named: 13, location_only: 1, missed: 2 }
        );
        assert_eq!(summary.found_fix, summary.credit.fix.matched());
        assert_eq!(summary.found_shown, summary.credit.shown.matched());
        assert_eq!(summary.found_reported, summary.credit.reported.matched());

        // Synthetic 3-review fixture matching the exact shape of the fresh table:
        // 3 required defects, all location-only at Fix, Shown, Reported (0/3/0).
        let mut fresh_cases = Vec::new();
        let mut fresh_slots = BTreeMap::new();
        for (idx, cid) in ["syn-f1", "syn-f2", "syn-f3"].into_iter().enumerate() {
            fresh_cases.push(EvalCase {
                id: cid.to_owned(),
                kind: CaseKind::Real,
                base: "a".to_owned(),
                head: "b".to_owned(),
                repo: String::new(),
                split: Some("dev".to_owned()),
                input: CaseInput::default(),
                defects: vec![GoldDefect {
                    file: format!("src/mod{idx}.rs"),
                    lines: (15, 17),
                    severity: "major".to_owned(),
                    required: true,
                    summary: String::new(),
                }],
            });
            let report = titled_report(
                &format!("rep-{cid}"),
                &[
                    ("F2", &format!("src/mod{idx}.rs"), 22, "fix", "Fresh wording", false),
                    ("F9", &format!("src/mod{idx}.rs"), 16, "ask", "Another fresh wording", false),
                ],
            );
            fresh_slots.insert((cid.to_owned(), 1), ReportSlot::Present(Box::new(report)));
        }
        let (_, fresh_summary) = grade_slots(&fresh_cases, 1, &Labels::new(), &fresh_slots);
        assert_eq!(fresh_summary.real_reviews, 3);
        assert_eq!(fresh_summary.required_defects, 3);
        assert_eq!(
            fresh_summary.credit.fix,
            CreditCounts { named: 0, location_only: 3, missed: 0 }
        );
        assert_eq!(
            fresh_summary.credit.shown,
            CreditCounts { named: 0, location_only: 3, missed: 0 }
        );
        assert_eq!(
            fresh_summary.credit.reported,
            CreditCounts { named: 0, location_only: 3, missed: 0 }
        );
        assert_eq!(fresh_summary.found_fix, 3);
    }

    #[test]
    fn repeats_stay_separate_and_missing_or_corrupt_reports_are_flagged_separately() {
        let dir = tempfile::tempdir().unwrap();
        let reports_dir = dir.path().join("reports");
        std::fs::create_dir_all(&reports_dir).unwrap();

        let cases = cases();
        // real-1 repeat 1 is MISSING; repeat 2 is PRESENT (verifies repeat index 2 is kept).
        let rep_r1_2 = titled_report("cr-r1-2", &[("F1", "src/a.rs", 20, "fix", "Near a", false)]);
        std::fs::write(reports_dir.join("real-1.2.json"), serde_json::to_vec(&rep_r1_2).unwrap())
            .unwrap();
        // clean-1 repeat 1 is PRESENT; repeat 2 is CORRUPT JSON.
        let rep_c1_1 = titled_report("cr-c1-1", &[]);
        std::fs::write(reports_dir.join("clean-1.1.json"), serde_json::to_vec(&rep_c1_1).unwrap())
            .unwrap();
        std::fs::write(reports_dir.join("clean-1.2.json"), b"{not valid json").unwrap();

        let slots = load_report_slots(&reports_dir, &cases, 2);
        let (grades, summary) = grade_slots(&cases, 2, &Labels::new(), &slots);

        assert_eq!(grades.len(), 2);
        assert_eq!(grades[0].id, "real-1");
        assert_eq!(grades[0].repeat, Some(2));
        assert_eq!(grades[0].report_id, "cr-r1-2");
        assert_eq!(grades[1].id, "clean-1");
        assert_eq!(grades[1].repeat, Some(1));
        assert_eq!(grades[1].report_id, "cr-c1-1");

        // Historical totals only count graded reports; missing coverage is separate.
        assert_eq!(summary.real_reviews, 1);
        assert_eq!(summary.clean_reviews, 1);
        assert_eq!(summary.required_defects, 2);
        assert_eq!(summary.expected_reviews, 4);
        assert_eq!(summary.missing_reviews, 2);
        assert_eq!(summary.missing_real_reviews, 1);
        assert_eq!(summary.missing_clean_reviews, 1);
        assert_eq!(summary.missing_required_defects, 2);
        assert_eq!(summary.missing_reports.len(), 2);
        assert_eq!(summary.missing_reports[0].case_id, "real-1");
        assert_eq!(summary.missing_reports[0].repeat, 1);
        assert_eq!(summary.missing_reports[0].reason, MissingReportReason::NotFound);
        assert_eq!(summary.missing_reports[1].case_id, "clean-1");
        assert_eq!(summary.missing_reports[1].repeat, 2);
        assert_eq!(summary.missing_reports[1].reason, MissingReportReason::ParseError);
        assert!(summary.missing_reports[1].detail.is_some());

        let text = summary.text();
        assert!(
            text.contains(
                "Missing coverage: 2 of 4 expected reviews missing (1 real covering 2 required defects, 1 clean)."
            ),
            "{text}"
        );
        // Round-trip serialization of summary + grades (existing consumer compatibility).
        let raw = serde_json::to_string(&summary).unwrap();
        let parsed: Summary = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed, summary);

        // Malformed report field text (e.g. private text in an invalid enum variant)
        // must never be echoed into MissingReport.detail or summary.json.
        let leaky = json!({
            "schemaVersion": 2, "id": "cr-leak", "worktree": "", "baseName": "main",
            "base": "a", "head": "b", "createdAtMs": 0, "filesChanged": 1,
            "additions": 1, "deletions": 0, "reviewers": [],
            "findings": [{
                "id": "F1", "tier": "PRIVATE_CUSTOMER_NOTE_LEAK", "severity": "major",
                "title": "", "file": "src/a.rs", "line": 1, "failureScenario": "",
                "consequence": "wrong_result", "trigger": "normal_use", "origin": "introduced",
                "evidence": "", "rule": "", "security": false, "reviewers": [],
                "corroborated": false, "grounded": true, "why": ""
            }],
            "notes": []
        });
        std::fs::write(reports_dir.join("real-1.1.json"), serde_json::to_vec(&leaky).unwrap())
            .unwrap();
        let slots = load_report_slots(&reports_dir, &cases, 2);
        let (_, summary) = grade_slots(&cases, 2, &Labels::new(), &slots);
        let leaked_entry = summary
            .missing_reports
            .iter()
            .find(|m| m.case_id == "real-1" && m.repeat == 1)
            .unwrap();
        assert_eq!(leaked_entry.reason, MissingReportReason::ParseError);
        let detail = leaked_entry.detail.as_deref().unwrap();
        assert!(detail.contains("invalid report schema"), "{detail}");
        assert!(!detail.contains("PRIVATE_CUSTOMER_NOTE_LEAK"), "{detail}");
        let serialized = serde_json::to_string(&summary).unwrap();
        assert!(!serialized.contains("PRIVATE_CUSTOMER_NOTE_LEAK"), "{serialized}");
    }
}
