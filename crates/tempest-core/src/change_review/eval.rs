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
}

pub fn grade(case: &EvalCase, report: &ReviewReport) -> CaseGrade {
    let shown = |finding: &&Finding| finding.tier != Tier::Withheld;
    let found = |keep: &dyn Fn(&&Finding) -> bool| {
        case.defects
            .iter()
            .filter(|defect| defect.required)
            .filter(|defect| report.findings.iter().filter(keep).any(|f| points_at(f, defect)))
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
            .filter(|finding| !case.defects.iter().any(|defect| points_at(finding, defect)))
            .count(),
        withheld: report.in_tier(Tier::Withheld).count(),
        reviewers_failed: report.reviewers.iter().filter(|run| run.error.is_some()).count(),
    }
}

/// Whether repeats of one case gave the same defect the same severity:
/// `(pairs that agree, pairs compared)`, over every defect (required or not)
/// and every two repeats that both reported it.
pub fn severity_agreement(case: &EvalCase, repeats: &[ReviewReport]) -> (usize, usize) {
    let mut agree = 0;
    let mut compared = 0;
    for defect in &case.defects {
        // The most severe finding a repeat has for the defect speaks for it.
        let given: Vec<Severity> = repeats
            .iter()
            .filter_map(|report| {
                report
                    .findings
                    .iter()
                    .filter(|finding| points_at(finding, defect))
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
}

pub fn summarize(grades: &[CaseGrade], agreement: (usize, usize)) -> Summary {
    let mut summary = Summary {
        severity_pairs_agreeing: agreement.0,
        severity_pairs: agreement.1,
        ..Default::default()
    };
    for grade in grades {
        summary.half_reviews += usize::from(grade.reviewers_failed > 0);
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

/// Grade saved reports: `reports` holds each case's repeats.
pub fn grade_all(
    cases: &[EvalCase],
    reports: &BTreeMap<String, Vec<ReviewReport>>,
) -> (Vec<CaseGrade>, Summary) {
    let mut grades = Vec::new();
    let mut agreement = (0, 0);
    for case in cases {
        let Some(repeats) = reports.get(&case.id) else { continue };
        grades.extend(repeats.iter().map(|report| grade(case, report)));
        let (agree, compared) = severity_agreement(case, repeats);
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
        let graded = grade(case, &review);
        assert_eq!(
            (graded.required, graded.found_must_fix, graded.found_shown, graded.found_reported),
            (2, 1, 1, 2)
        );
        assert_eq!((graded.must_fix, graded.shown, graded.withheld), (1, 4, 1));
        assert_eq!(graded.shown_unmatched, 2);
        assert_eq!(graded.reviewers_failed, 1);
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
        let (grades, summary) = grade_all(&cases, &reports);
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
