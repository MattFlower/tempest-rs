//! Re-review: a review of a change that has been reviewed before looks
//! only at what was edited since.
//!
//! A second whole review words everything differently, so it surfaces
//! fresh small findings all over the change; the agent fixes those too,
//! and the change grows with every round. So when the worktree has a saved
//! review of the same change:
//!
//! - new findings may come only from the edit: the reviewers are shown it,
//!   and `decide` ties each finding to a line it wrote, as it ties a
//!   finding to the change in a whole review;
//! - what the earlier review put under Fix and Ask first is carried
//!   forward, each with an answer: resolved, still present, or cannot tell.
//!   The checker is asked from the code. That a finding's lines changed is
//!   never taken for an answer, and `resolved` counts only with the code
//!   that makes it so quoted and found. A finding whose file the edit did
//!   not touch is carried as it was, and nobody is asked.
//!
//! What the round did (how much the edit changed, what became of the
//! earlier findings, how many new ones) is recorded in the report.

use std::path::Path;

use super::decide::{self, Sources};
use super::scope::{self, ChangeScope};
use super::{
    CHECK_BATCH, Carried, Finding, MAX_CHECKED, ReviewReport, Round, Standing, Tier, WithheldAs,
    follow_ups, lenient_text, page,
};
use crate::config::Paths;
use crate::pr::understanding::{RedactKeys, extract_json_object, strip_nulls};
use serde::Deserialize;
use serde_json::Value;

/// The review a re-review follows, and what was edited since.
pub(super) struct Earlier {
    pub report: ReviewReport,
    /// The change's edit since that review. May be empty.
    pub fix: ChangeScope,
}

/// The saved review this one can follow, or why the whole change is
/// reviewed: there is none, it was of another base or of commits no longer
/// under `HEAD` (a rebase, an amended commit), or the state it reviewed is
/// not to be had.
pub(super) fn earlier(
    paths: &Paths,
    scope: &ChangeScope,
    git: &Path,
    full: bool,
    previous_report: Option<&ReviewReport>,
) -> Result<Earlier, String> {
    if full {
        return Err("a review of the whole change was asked for".to_owned());
    }
    let report = match previous_report {
        Some(report) => report.clone(),
        None => page::latest_report(paths, &scope.worktree.to_string_lossy())
            .ok_or_else(|| "this change has not been reviewed before".to_owned())?,
    };
    let id = &report.id;
    let Some(tree) = report.reviewed_tree.clone() else {
        return Err(format!("the earlier review ({id}) did not record the state it reviewed"));
    };
    if report.base != scope.base {
        return Err(format!(
            "the change is measured against another commit than the earlier review ({id}) measured it against"
        ));
    }
    if !scope::in_history(&scope.worktree, git, &report.head) {
        return Err(format!(
            "the commit the earlier review ({id}) was of is no longer in this branch's history"
        ));
    }
    if !scope::has_tree(&scope.worktree, git, &tree) {
        return Err(format!(
            "the state the earlier review ({id}) was of is no longer in the repository"
        ));
    }
    let fix = scope.since(git, &tree).map_err(|error| {
        format!("what was edited since the earlier review ({id}) could not be read: {error}")
    })?;
    Ok(Earlier { report, fix })
}

/// An earlier finding as this review carries it.
fn carry(earlier: &ReviewReport, finding: &Finding, standing: Standing) -> Finding {
    let mut carried = finding.clone();
    if let Some(check) = &mut carried.check {
        check.harm_why = decide::standalone_harm_why(&check.harm_why);
    }
    carried.carried = Some(Carried {
        review: earlier.id.clone(),
        id: finding.id.clone(),
        rounds: finding.carried.as_ref().map_or(1, |before| before.rounds + 1),
        standing,
        ..Default::default()
    });
    carried
}

/// What the earlier review left owing.
pub(super) struct Obligations {
    /// Under Fix or Ask first, in a file the edit touched: the checker is
    /// asked how each stands. In batches of [`CHECK_BATCH`].
    pub asked: Vec<Finding>,
    /// Carried as they were, with nobody asked.
    pub kept: Vec<Finding>,
}

/// The earlier review's findings that this one answers for. What it
/// withheld is not carried: it was not shown then and is not owed anything
/// now. The architecture check's findings are made afresh from the
/// dependency graph ([`carry_architecture`]).
pub(super) fn obligations(paths: &Paths, earlier: &Earlier) -> Obligations {
    let report = &earlier.report;
    let decisions = follow_ups::decisions(paths, &follow_ups::repository(report));
    let mut owed = Obligations { asked: Vec::new(), kept: Vec::new() };
    for finding in report.findings.iter().filter(|finding| !finding.architecture) {
        match finding.tier {
            Tier::Fix | Tier::Ask if earlier.fix.has_file(&finding.file) => {
                if owed.asked.len() < MAX_CHECKED {
                    owed.asked.push(carry(report, finding, Standing::CannotTell));
                } else {
                    let mut kept = carry(report, finding, Standing::CannotTell);
                    if let Some(carried) = &mut kept.carried {
                        carried.why = format!("more than {MAX_CHECKED} findings to check again");
                    }
                    owed.kept.push(kept);
                }
            }
            Tier::Fix | Tier::Ask => owed.kept.push(carry(report, finding, Standing::Unchanged)),
            // Still the user's to choose for, unless they have since. A
            // carried finding keeps its words, so what was chosen for it
            // under any earlier review's id is found by them.
            Tier::FollowUp => {
                let mut kept = carry(report, finding, Standing::Unchanged);
                let decided = decisions.iter().any(|decision| {
                    decision.title == finding.title
                        && decision.file == finding.file
                        && decision.failure_scenario == finding.failure_scenario
                });
                if decided {
                    kept.tier = Tier::Withheld;
                    kept.withheld_as = Some(WithheldAs::AlreadyDecided);
                    kept.why = "you have already decided what to do about it".to_owned();
                }
                owed.kept.push(kept);
            }
            Tier::Withheld => {}
        }
    }
    owed
}

/// How one earlier finding stands, as the checker answers it.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct StandingAnswer {
    #[serde(deserialize_with = "lenient_text")]
    pub(super) key: String,
    pub(super) standing: Standing,
    #[serde(deserialize_with = "lenient_text")]
    pub(super) quote: String,
    #[serde(deserialize_with = "lenient_text")]
    pub(super) source: String,
    #[serde(deserialize_with = "lenient_text")]
    pub(super) why: String,
}

impl RedactKeys for StandingAnswer {
    fn redact_keys(&mut self, redact: &dyn Fn(&str) -> String) {
        self.quote = redact(&self.quote);
        self.source = redact(&self.source);
        self.why = redact(&self.why);
    }
}

impl RedactKeys for Vec<StandingAnswer> {
    fn redact_keys(&mut self, redact: &dyn Fn(&str) -> String) {
        for answer in self {
            answer.redact_keys(redact);
        }
    }
}

pub(super) fn parse_standings(raw: &str) -> Result<Vec<StandingAnswer>, String> {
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

/// Put the checker's answers on the findings it was asked about, batch by
/// batch as they were asked. `resolved` stands only where the code quoted
/// for it is found where it is said to be (`fix_sources` reads the files
/// as they are and the lines the edit removed); otherwise, and with no
/// answer, the finding stays where it was, marked as not settled. Returns
/// how many were left without an answer.
pub(super) fn settle(
    asked: &mut [Finding],
    answers: Vec<Result<Vec<StandingAnswer>, String>>,
    fix_sources: &mut Sources<'_>,
) -> usize {
    let mut unanswered = 0;
    let mut answers = answers.into_iter();
    for batch in asked.chunks_mut(CHECK_BATCH) {
        // A run that failed, or never came back, answered for nothing.
        let answers = answers.next().and_then(Result::ok).unwrap_or_default();
        for finding in batch {
            // Only an answer from the run that was asked about it counts.
            let answer =
                answers.iter().find(|answer| answer.key.trim().eq_ignore_ascii_case(&finding.id));
            let Some(carried) = &mut finding.carried else { continue };
            let Some(answer) = answer else {
                unanswered += 1;
                carried.why = "the check did not answer for it".to_owned();
                continue;
            };
            carried.why = answer.why.trim().to_owned();
            carried.standing = match answer.standing {
                Standing::Resolved => {
                    carried.quote = answer.quote.trim().to_owned();
                    carried.source = answer.source.trim().to_owned();
                    if fix_sources.has_quote(&answer.source, &answer.quote, None) {
                        Standing::Resolved
                    } else {
                        carried.why = format!(
                            "the check called it resolved, but the code it quoted for that was not found where it said: {}",
                            carried.why
                        )
                        .trim_end_matches(": ")
                        .to_owned();
                        Standing::CannotTell
                    }
                }
                Standing::StillPresent => Standing::StillPresent,
                // `unchanged` is not the checker's to say.
                Standing::CannotTell | Standing::Unchanged => Standing::CannotTell,
            };
            if carried.standing == Standing::Resolved {
                finding.tier = Tier::Withheld;
                finding.withheld_as = Some(WithheldAs::Resolved);
                finding.why = "resolved since the last review".to_owned();
            }
        }
    }
    unanswered
}

/// The architecture check is run afresh on every review, and the graph
/// answers for its earlier findings: one made again is still present, and
/// one that is gone is resolved.
pub(super) fn carry_architecture(earlier: &ReviewReport, findings: &mut Vec<Finding>) {
    let same = |a: &Finding, b: &Finding| a.title == b.title && a.file == b.file;
    let before: Vec<&Finding> = earlier
        .findings
        .iter()
        .filter(|finding| finding.architecture && matches!(finding.tier, Tier::Fix | Tier::Ask))
        .collect();
    for finding in findings.iter_mut().filter(|finding| finding.architecture) {
        if let Some(old) = before.iter().find(|old| same(old, finding)) {
            finding.carried = carry(earlier, old, Standing::StillPresent).carried;
        }
    }
    let gone: Vec<Finding> = before
        .into_iter()
        .filter(|old| !findings.iter().any(|finding| finding.architecture && same(old, finding)))
        .map(|old| {
            let mut gone = carry(earlier, old, Standing::Resolved);
            gone.tier = Tier::Withheld;
            gone.withheld_as = Some(WithheldAs::Resolved);
            gone.why = "resolved since the last review".to_owned();
            if let Some(carried) = &mut gone.carried {
                carried.why = "the dependency graph no longer has it".to_owned();
            }
            gone
        })
        .collect();
    findings.extend(gone);
}

/// What this round did, from the report's findings as they ended up.
pub(super) fn round(earlier: &Earlier, findings: &[Finding]) -> Round {
    let shown = |finding: &&Finding| matches!(finding.tier, Tier::Fix | Tier::Ask);
    Round {
        number: earlier.report.round.as_ref().map_or(1, |round| round.number.max(1)) + 1,
        full_because: None,
        previous: Some(earlier.report.id.clone()),
        fix_files: earlier.fix.files.len(),
        fix_additions: earlier.fix.additions(),
        fix_deletions: earlier.fix.deletions(),
        resolved: findings
            .iter()
            .filter(|finding| finding.withheld_as == Some(WithheldAs::Resolved))
            .count(),
        still_open: findings.iter().filter(shown).filter(|f| f.carried.is_some()).count(),
        new_findings: findings.iter().filter(shown).filter(|f| f.carried.is_none()).count(),
    }
}

/// Whether `quote` is in the file `source` names as that file stood in the
/// state the earlier review covered: what makes a checker's "this was
/// there before the edit" count.
pub(super) fn was_reviewed(fix: &ChangeScope, git: &Path, source: &str, quote: &str) -> bool {
    let Some(tree) = fix.since.as_deref() else {
        return false;
    };
    // `src/a.rs:12-14`, `src/a.rs (some_function)`.
    let path = source.split_whitespace().next().unwrap_or_default();
    let path = path.split(':').next().unwrap_or_default();
    let Some(path) = scope::relative_path(&fix.worktree, path) else {
        return false;
    };
    scope::git(&fix.worktree, git, &["show", &format!("{tree}:{path}")])
        .is_ok_and(|text| decide::quoted_in_text(quote, &text))
}
