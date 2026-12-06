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
//! - of the defects that had to be found, how many are under Must fix, how
//!   many are shown at all, and how many a reviewer reported even if the
//!   report then withheld it (the gap is what the filter costs);
//! - on clean changes, how often anything is under Must fix (a false block)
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

/// Whether `finding` is the case's recorded defect number `index`: by what
/// its judgement says when it has been judged, and otherwise by where it
/// points.
pub fn is_defect(case: &EvalCase, judged: &[Judgement], finding: &Finding, index: usize) -> bool {
    match named(judged, finding) {
        Some(judgement) => judgement.recorded == Some(index),
        None => case.defects.get(index).is_some_and(|defect| points_at(finding, defect)),
    }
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
/// and by where the report put them (Must fix, Worth a look, withheld).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Outcomes(pub [[usize; 3]; 6]);

impl Outcomes {
    fn add(&mut self, truth: Truth, tier: Tier) {
        let column = match tier {
            Tier::MustFix => 0,
            Tier::WorthALook => 1,
            Tier::Withheld => 2,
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

    /// `[must fix, worth a look, withheld]` for one kind.
    pub fn of(&self, truth: Truth) -> [usize; 3] {
        self.0[truth as usize]
    }

    /// The table, and the three figures it is kept for.
    pub fn text(&self) -> String {
        let shown = |truth: Truth| self.of(truth)[0] + self.of(truth)[1];
        let all_shown: usize = Truth::ALL.iter().map(|truth| shown(*truth)).sum();
        let judged_shown = all_shown - shown(Truth::Unjudged);
        let mut lines = vec![
            format!(
                "Findings, by what they turned out to be ({judged_shown} of the {all_shown} shown are judged):"
            ),
            format!("  {:<27}{:>8}{:>14}{:>10}", "", "Must fix", "Worth a look", "Withheld"),
        ];
        for truth in Truth::ALL {
            let [must, look, withheld] = self.of(truth);
            lines.push(format!("  {:<27}{must:>8}{look:>14}{withheld:>10}", truth.label()));
        }
        let small = self.of(Truth::Small);
        let serious = self.of(Truth::Serious);
        lines.push(format!(
            "  Shown where there is no defect:            {} of the shown that are judged",
            share(shown(Truth::NotADefect), judged_shown)
        ));
        lines.push(format!(
            "  Small defects rated as Must fix:           {} of the small defects shown",
            share(small[0], small[0] + small[1])
        ));
        lines.push(format!(
            "  Serious defects not under Must fix:        {} of the serious defects reported",
            share(serious[1] + serious[2], serious.iter().sum())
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
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CaseGrade {
    pub id: String,
    pub clean: bool,
    /// Defects that had to be found.
    pub required: usize,
    /// Of those, how many are under Must fix.
    pub found_must_fix: usize,
    /// How many are shown at all (Must fix or Worth a look).
    pub found_shown: usize,
    /// How many a reviewer reported, shown or withheld.
    pub found_reported: usize,
    pub must_fix: usize,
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
    let shown = |finding: &&Finding| finding.tier != Tier::Withheld;
    let found = |keep: &dyn Fn(&&Finding) -> bool| {
        case.defects
            .iter()
            .enumerate()
            .filter(|(_, defect)| defect.required)
            .filter(|(index, _)| {
                report.findings.iter().filter(keep).any(|f| is_defect(case, judged, f, *index))
            })
            .count()
    };
    CaseGrade {
        id: case.id.clone(),
        clean: case.kind == CaseKind::Clean,
        required: case.defects.iter().filter(|defect| defect.required).count(),
        found_must_fix: found(&|finding| finding.tier == Tier::MustFix),
        found_shown: found(&shown),
        found_reported: found(&|_| true),
        must_fix: report.in_tier(Tier::MustFix).count(),
        shown: report.findings.iter().filter(shown).count(),
        shown_unmatched: report
            .findings
            .iter()
            .filter(shown)
            .filter(|finding| {
                !(0..case.defects.len()).any(|index| is_defect(case, judged, finding, index))
            })
            .count(),
        withheld: report.in_tier(Tier::Withheld).count(),
        reviewers_failed: report.reviewers.iter().filter(|run| run.error.is_some()).count(),
        outcomes,
        named: report.findings.iter().filter(|f| named(judged, f).is_some()).count(),
        findings: report.findings.len(),
    }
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
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    pub real_reviews: usize,
    pub clean_reviews: usize,
    pub required_defects: usize,
    pub found_must_fix: usize,
    pub found_shown: usize,
    pub found_reported: usize,
    /// Shown on real cases and pointing at no known defect.
    pub real_shown_unmatched: usize,
    pub real_shown: usize,
    /// Clean reviews with anything under Must fix.
    pub clean_blocked: usize,
    pub clean_must_fix: usize,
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
            summary.clean_blocked += usize::from(grade.must_fix > 0);
            summary.clean_must_fix += grade.must_fix;
            summary.clean_shown += grade.shown;
            summary.clean_withheld += grade.withheld;
        } else {
            summary.real_reviews += 1;
            summary.required_defects += grade.required;
            summary.found_must_fix += grade.found_must_fix;
            summary.found_shown += grade.found_shown;
            summary.found_reported += grade.found_reported;
            summary.real_shown += grade.shown;
            summary.real_shown_unmatched += grade.shown_unmatched;
        }
    }
    summary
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
                "  Required defects under Must fix:   {}",
                share(self.found_must_fix, self.required_defects)
            ),
            format!(
                "  Required defects shown at all:     {}",
                share(self.found_shown, self.required_defects)
            ),
            format!(
                "  Required defects reported at all:  {}",
                share(self.found_reported, self.required_defects)
            ),
            format!(
                "  Shown, at no known defect:         {}",
                each(self.real_shown_unmatched, self.real_reviews)
            ),
            format!("Clean changes: {} reviews", self.clean_reviews),
            format!(
                "  Reviews with a Must fix:           {}",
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
        if self.half_reviews > 0 {
            lines.push(format!(
                "{} reviews had a reviewer that did not finish; nothing in them could be Must fix.",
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
        grades.extend(repeats.iter().map(|report| grade(case, judged, report)));
        let (agree, compared) = severity_agreement(case, judged, repeats);
        agreement = (agreement.0 + agree, agreement.1 + compared);
    }
    let summary = summarize(&grades, agreement);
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
            ("src/a.rs", 15, "must_fix", "major"),
            // Six after the second: not it. Shown, and at nothing known.
            ("src/b.rs", 13, "worth_a_look", "major"),
            // The second, but withheld.
            ("src/b.rs", 7, "withheld", "minor"),
            // The optional one: not required, and not unmatched either.
            ("src/a.rs", 92, "worth_a_look", "major"),
            // About the file as a whole: points at nothing.
            ("src/a.rs", 0, "worth_a_look", "major"),
        ]);
        let graded = grade(case, &[], &review);
        assert_eq!(
            (graded.required, graded.found_must_fix, graded.found_shown, graded.found_reported),
            (2, 1, 1, 2)
        );
        assert_eq!((graded.must_fix, graded.shown, graded.withheld), (1, 4, 1));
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
            ("x.rs", 11, "must_fix", "major"),
            // The same one, shown lower, and once withheld.
            ("x.rs", 12, "worth_a_look", "major"),
            ("x.rs", 10, "withheld", "minor"),
            // Nothing is wrong here.
            ("x.rs", 40, "worth_a_look", "major"),
            // Real, and older than the change.
            ("x.rs", 70, "must_fix", "major"),
            // Two judgements of this place disagree and none names it.
            ("w.rs", 5, "worth_a_look", "major"),
            // Only the judgement of the place applies: the other names its finding.
            ("y.rs", 5, "worth_a_look", "major"),
            // One names this.
            ("y.rs", 6, "worth_a_look", "major"),
            // Nobody looked.
            ("z.rs", 1, "must_fix", "major"),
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
            ("src/a.rs", 21, "must_fix", "major"),
            // Nowhere near the second defect's lines, and it.
            ("src/b.rs", 40, "worth_a_look", "major"),
        ]);
        by_claim.findings[0].title = "Beside it".to_owned();
        by_claim.findings[1].title = "Far from it".to_owned();
        let by_claim = grade(&cases[0], &labels["real-1"], &by_claim);
        assert_eq!((by_claim.found_must_fix, by_claim.found_shown), (0, 1));
        assert_eq!(by_claim.shown_unmatched, 1);
        assert_eq!((by_claim.named, by_claim.findings), (2, 2));
        // The recorded defect's severity speaks, not the judgement's.
        assert_eq!(by_claim.outcomes.of(Truth::Serious), [0, 1, 0]);
        assert_eq!(by_claim.outcomes.of(Truth::Small), [1, 0, 0]);

        // A recorded defect is a judgement too, by its severity.
        let real = report(&[
            ("src/a.rs", 21, "worth_a_look", "major"),
            ("src/b.rs", 7, "withheld", "minor"),
            ("src/a.rs", 92, "must_fix", "major"),
        ]);
        let real = grade(&cases[0], &[], &real);
        assert_eq!(real.outcomes.of(Truth::Serious), [0, 1, 1]);
        assert_eq!(real.outcomes.of(Truth::Small), [1, 0, 0]);

        let summary = summarize(&[graded, real], (0, 0));
        let text = summary.text();
        assert!(text.contains("(8 of the 10 shown are judged)"), "{text}");
        assert!(text.contains("Shown where there is no defect:            1/8 (12%)"), "{text}");
        assert!(text.contains("Small defects rated as Must fix:           2/4 (50%)"), "{text}");
        assert!(text.contains("Serious defects not under Must fix:        2/2 (100%)"), "{text}");
    }

    #[test]
    fn the_summary_keeps_clean_and_real_apart() {
        let cases = cases();
        let mut reports = BTreeMap::new();
        reports.insert(
            "real-1".to_owned(),
            vec![
                report(&[
                    ("src/a.rs", 20, "must_fix", "major"),
                    ("src/b.rs", 7, "withheld", "minor"),
                ]),
                report(&[
                    ("src/a.rs", 22, "worth_a_look", "blocker"),
                    ("src/b.rs", 7, "withheld", "minor"),
                ]),
                report(&[("src/a.rs", 21, "must_fix", "major")]),
            ],
        );
        reports.insert(
            "clean-1".to_owned(),
            vec![
                report(&[("x.rs", 1, "must_fix", "major")]),
                report(&[("x.rs", 1, "withheld", "nit")]),
            ],
        );
        let (grades, summary) = grade_all(&cases, &Labels::new(), &reports);
        assert_eq!(grades.len(), 5);
        assert_eq!((summary.real_reviews, summary.clean_reviews), (3, 2));
        assert_eq!(
            (
                summary.required_defects,
                summary.found_must_fix,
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
        assert!(text.contains("Required defects under Must fix:   2/6 (33%)"), "{text}");
        assert!(text.contains("Reviews with a Must fix:           1/2 (50%)"), "{text}");
        assert!(
            text.contains("Findings shown:                    0.5 per review (1 in 2)"),
            "{text}"
        );
        assert!(text.contains("across repeats: 2/4 (50%)"), "{text}");
        assert!(text.contains("5 reviews had a reviewer that did not finish"), "{text}");
    }
}
