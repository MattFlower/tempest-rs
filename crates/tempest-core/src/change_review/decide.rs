//! From what reviewers reported to what the author is shown. No model
//! takes part: the same facts always give the same severity and the same
//! place in the report.
//!
//! - Severity is consequence × trigger (the rubric approved for
//!   Limitless's review evals, with its wording made general).
//! - A finding counts as part of the change only when it is tied to a
//!   line the change touches. Otherwise it is kept, and not shown.
//! - What is left is checked ([`settle`]): a finding goes to the author's
//!   fix list only if it holds, this change caused it, and nothing written
//!   says the behaviour is meant. Where something written does say so, the
//!   finding is one to ask about, with the quotation. The checker answers
//!   those three questions; where the finding goes is decided here.
//!
//! Nothing is deleted on the way: a finding that is not shown is withheld
//! with its reason, and can be asked for.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use super::scope::{ChangeScope, relative_path};
use super::{
    Cause, Check, Consequence, Finding, Harm, Holds, Intent, Origin, RawFinding, Reading, Severity,
    Since, Tier, Trigger, WithheldAs,
};
use crate::pr::understanding::{normalize_ws, strip_quote_marks};

/// A quoted line shorter than this says too little to be looked for.
const MIN_EVIDENCE_CHARS: usize = 6;
const MIN_RULE_CHARS: usize = 12;
/// How many findings that only one reviewer reported are listed when
/// they could not be checked.
pub const MAX_UNCONFIRMED: usize = 5;
/// A quotation shorter than this says too little to be looked for.
pub(super) const MIN_QUOTE_CHARS: usize = 12;
/// Files larger than this are not read to check a quotation.
const MAX_FILE_BYTES: u64 = 2_000_000;

/// The worktree's files as the checks read them, each read once.
pub struct Sources<'a> {
    scope: &'a ChangeScope,
    files: HashMap<String, Option<String>>,
    rules: String,
}

impl<'a> Sources<'a> {
    pub fn new(scope: &'a ChangeScope) -> Self {
        let rules =
            scope.rules.iter().map(|(_, text)| normalize_ws(text)).collect::<Vec<_>>().join(" ");
        Sources { scope, files: HashMap::new(), rules }
    }

    /// `path` as it is now and every line the diff shows for it (so that
    /// a removed line can be quoted), whitespace made uniform.
    fn text(&mut self, path: &str) -> Option<&str> {
        let scope = self.scope;
        self.files
            .entry(path.to_owned())
            .or_insert_with(|| {
                let on_disk = scope.worktree.join(path);
                // A plain file only: a link could lead out of the worktree,
                // and a pipe would never finish being read.
                let small = std::fs::symlink_metadata(&on_disk)
                    .is_ok_and(|m| m.is_file() && m.len() <= MAX_FILE_BYTES);
                let mut text = small
                    .then(|| std::fs::read_to_string(&on_disk).ok())
                    .flatten()
                    .map(|text| normalize_ws(&text));
                if let Some(file) = scope.files.iter().find(|file| file.path == path) {
                    let rows: Vec<&str> = file.rows.iter().map(|row| row.text.as_str()).collect();
                    let rows = normalize_ws(&rows.join("\n"));
                    text = Some(text.map_or(rows.clone(), |text| format!("{text} {rows}")));
                }
                text
            })
            .as_deref()
    }
}

/// Text with the marks that open a comment line taken out, so that a
/// comment quoted as one sentence is found where it runs over lines.
fn without_comment_marks(text: &str) -> String {
    text.split_whitespace()
        .filter(|word| {
            !matches!(*word, "//" | "///" | "//!" | "/*" | "/**" | "*/" | "*" | "#" | ">")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

impl Sources<'_> {
    /// Whether `quote` is written where `source` says: a file of the
    /// worktree (`src/a.rs:12`), or the request. An ellipsis in the
    /// quotation stands for words left out.
    pub fn has_quote(&mut self, source: &str, quote: &str, request: Option<&str>) -> bool {
        let source = source.trim();
        let haystack = if source.to_lowercase().starts_with("request") {
            request.map(without_comment_marks)
        } else {
            // `src/a.rs:12-14`, `src/a.rs (some_function)`.
            let path = source.split_whitespace().next().unwrap_or_default();
            let path = path.split(':').next().unwrap_or_default();
            relative_path(&self.scope.worktree, path)
                .and_then(|path| self.text(&path).map(without_comment_marks))
        };
        haystack.is_some_and(|haystack| quote_is_in(quote, &haystack))
    }
}

/// Whether `quote` is in `haystack`, which has had its comment marks taken
/// out. An ellipsis in the quotation stands for words left out.
fn quote_is_in(quote: &str, haystack: &str) -> bool {
    let quote = without_comment_marks(strip_quote_marks(quote)).replace('…', "...");
    let pieces: Vec<&str> = quote
        .split("...")
        .map(str::trim)
        .filter(|piece| piece.chars().count() >= MIN_QUOTE_CHARS)
        .collect();
    !pieces.is_empty() && pieces.iter().all(|piece| haystack.contains(piece))
}

/// Whether `quote` is written in `text`, a file's contents.
pub fn quoted_in_text(quote: &str, text: &str) -> bool {
    quote_is_in(quote, &without_comment_marks(&normalize_ws(text)))
}

/// A quoted line as the file would have it: without the line number and
/// `+`/`-` a reviewer may have copied from the diff it was shown.
fn without_diff_margin(line: &str) -> &str {
    let rest = line.trim_start().trim_start_matches(|c: char| c.is_ascii_digit());
    let rest = rest.strip_prefix(' ').unwrap_or(rest);
    rest.strip_prefix(['+', '-']).unwrap_or(rest)
}

/// Whether the code a finding quotes is really in the file it names: at
/// least one telling line, and at least half of those quoted.
fn quoted_code_is_there(evidence: &str, haystack: &str) -> bool {
    let lines: Vec<String> = evidence
        .lines()
        .filter(|line| !line.trim_start().starts_with("```"))
        .map(normalize_ws)
        .filter(|line| line.chars().count() >= MIN_EVIDENCE_CHARS)
        .collect();
    let found = lines
        .iter()
        .filter(|line| {
            haystack.contains(line.as_str())
                || Some(normalize_ws(without_diff_margin(line)))
                    .filter(|bare| bare.chars().count() >= MIN_EVIDENCE_CHARS)
                    .is_some_and(|bare| haystack.contains(&bare))
        })
        .count();
    found > 0 && found * 2 >= lines.len()
}

/// One reviewer's finding with what the checks made of it.
#[derive(Clone, Debug)]
pub struct Assessed {
    pub raw: RawFinding,
    /// Which reviewer, from 0.
    pub reviewer: usize,
    /// The file it names, if that is a path inside the worktree.
    pub file: Option<String>,
    pub severity: Severity,
    /// Tied to a line the change touches.
    pub in_change: bool,
    /// Tied to a line the change wrote, not only to one beside it.
    pub on_written_line: bool,
    /// The code it quotes is in the file it names.
    pub grounded: bool,
    pub rule_verified: bool,
    /// Why it is not shown, when it is not.
    pub withheld: Option<(WithheldAs, String)>,
}

fn severity(
    raw: &RawFinding,
    has_request: bool,
    rule_verified: bool,
) -> (Severity, Option<String>) {
    use Consequence::*;
    let trigger_free = |severity| (severity, None);
    // An input traced past a filter is not rated by how odd the input is:
    // getting past it is what the pass was asked for. The check decides.
    if raw.focused {
        return trigger_free(Severity::Major);
    }
    let class = match raw.consequence {
        DataLoss | SecretLeak | BoundaryBreak | Outage => Severity::Blocker,
        Crash | WrongResult | SilentFailure | LostWork | BypassableCheck | CompatBreak => {
            Severity::Major
        }
        // What the request names, and what the repository wrote down, are
        // requirements whatever it takes to trip over them.
        UnmetRequirement if has_request => return trigger_free(Severity::Major),
        UnmetRequirement => {
            return (Severity::Minor, Some("no request was given to check it against".to_owned()));
        }
        RuleViolation if rule_verified => return trigger_free(Severity::Major),
        RuleViolation => {
            return (
                Severity::Minor,
                Some("the rule it quotes is not in the repository's rules".to_owned()),
            );
        }
        TestGap => return (Severity::Minor, Some("a missing or weak test only".to_owned())),
        Nuisance => return (Severity::Minor, Some("a cosmetic or diagnostic cost".to_owned())),
        Style => return (Severity::Nit, Some("style".to_owned())),
        Unclear => return (Severity::Minor, Some("no consequence was stated".to_owned())),
    };
    match raw.trigger {
        Trigger::NormalUse => (class, None),
        // A leaked secret stays leaked however odd the path to it.
        _ if raw.consequence == SecretLeak => (Severity::Major, None),
        Trigger::Unusual => (Severity::Minor, Some("needs an unusual input or timing".to_owned())),
        Trigger::OperatorAction => {
            (Severity::Minor, Some("needs someone to step in by hand".to_owned()))
        }
        Trigger::Unclear => (Severity::Minor, Some("no realistic trigger was stated".to_owned())),
    }
}

/// Check one finding against the change and rate it.
pub fn assess(
    sources: &mut Sources<'_>,
    raw: RawFinding,
    reviewer: usize,
    has_request: bool,
) -> Assessed {
    let scope = sources.scope;
    let worktree: &Path = &scope.worktree;
    let file = relative_path(worktree, &raw.file);
    let cause = relative_path(worktree, &raw.caused_by_file);
    let in_change = cause.as_deref().is_some_and(|path| scope.touches(path, raw.caused_by_line))
        || file.as_deref().is_some_and(|path| scope.touches(path, raw.line));
    let written = cause.as_deref().is_some_and(|path| scope.writes(path, raw.caused_by_line))
        || file.as_deref().is_some_and(|path| scope.writes(path, raw.line));
    let grounded = [file.as_deref(), cause.as_deref()].into_iter().flatten().any(|path| {
        sources.text(path).is_some_and(|text| quoted_code_is_there(&raw.evidence, text))
    });
    // Reviewers are shown the rules as a quotation, and may copy its `>`.
    let rule: Vec<&str> =
        strip_quote_marks(&raw.rule).split_whitespace().filter(|word| *word != ">").collect();
    let rule = rule.join(" ");
    let rule_verified = rule.chars().count() >= MIN_RULE_CHARS && sources.rules.contains(&rule);
    let (severity, why_low) = severity(&raw, has_request, rule_verified);

    // Only what a request names may lie outside the change.
    let asked_for = has_request
        && raw.origin == Origin::Requested
        && raw.consequence == Consequence::UnmetRequirement;
    let withheld = if raw.origin == Origin::PreExisting {
        Some((WithheldAs::PreExisting, "was there before this change".to_owned()))
    } else if !in_change && !asked_for {
        // Kept rather than dropped: a line number that is off by a hunk
        // should not cost a real finding for good.
        Some((WithheldAs::OutOfScope, "not tied to a line this change touches".to_owned()))
    } else if severity < Severity::Major {
        let kind = if severity == Severity::Nit { WithheldAs::Nit } else { WithheldAs::Minor };
        Some((kind, why_low.unwrap_or_else(|| "minor".to_owned())))
    } else {
        None
    };
    Assessed {
        raw,
        reviewer,
        file,
        severity,
        in_change,
        // What a request names may lie anywhere.
        on_written_line: written || asked_for,
        grounded,
        rule_verified,
        withheld,
    }
}

/// In a re-review, where `assess` was given the edit since the earlier
/// review as the change: a finding not tied to that edit is withheld as
/// outside it, whatever else is true of it. The earlier review covered
/// those lines, and a second opinion on them is how a change grows; so it
/// is not offered as a follow-up either.
pub fn outside_fix(assessed: &mut Assessed) {
    if !assessed.in_change {
        assessed.on_written_line = false;
        assessed.withheld = Some((
            WithheldAs::OutsideFix,
            "not tied to a line written since the last review, which covered the rest".to_owned(),
        ));
    }
}

fn words(finding: &RawFinding) -> HashSet<String> {
    format!("{} {}", finding.title, finding.failure_scenario)
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.len() > 2)
        .map(str::to_lowercase)
        .collect()
}

/// Pair findings without a model, for when the pairing step fails: the
/// same file, lines close together, and much the same words. Strict on
/// purpose, since a wrong pair would mark a finding as found by both.
pub fn pair_by_text(a: &[RawFinding], b: &[RawFinding]) -> Vec<(usize, usize)> {
    const LINES_APART: usize = 20;
    const ALIKE: f64 = 0.7;
    let mut taken = HashSet::new();
    let mut pairs = Vec::new();
    for (i, left) in a.iter().enumerate() {
        let left_words = words(left);
        let best = b
            .iter()
            .enumerate()
            .filter(|(j, right)| {
                !taken.contains(j)
                    && !left.file.trim().is_empty()
                    && left.file.trim() == right.file.trim()
                    && left.line.abs_diff(right.line) <= LINES_APART
            })
            .map(|(j, right)| {
                let right_words = words(right);
                let both = left_words.intersection(&right_words).count() as f64;
                let either = left_words.union(&right_words).count().max(1) as f64;
                (j, both / either)
            })
            .filter(|(_, alike)| *alike >= ALIKE)
            .max_by(|x, y| x.1.total_cmp(&y.1));
        if let Some((j, _)) = best {
            taken.insert(j);
            pairs.push((i, j));
        }
    }
    pairs
}

fn shown(finding: &Assessed) -> bool {
    finding.withheld.is_none()
}

fn report_one(group: &[&Assessed], reviewer_names: &[String]) -> Finding {
    let any_shown = group.iter().any(|f| shown(f));
    let all_shown = group.iter().all(|f| shown(f));
    let grounded = group.iter().any(|f| f.grounded);
    let corroborated = group.len() > 1;
    // Two reviewers who rate it differently: the lower rating stands, and
    // the account shown is the one that gives it, so that the facts in the
    // report are the facts the severity came from. Between equals, the one
    // whose quotation was found, then the fuller.
    let lead = group
        .iter()
        .filter(|f| shown(f) == any_shown)
        .max_by_key(|f| (std::cmp::Reverse(f.severity), f.grounded, f.raw.failure_scenario.len()))
        .expect("a group has a member");
    let severity = lead.severity;
    // A quotation that was not found is not passed on when another was.
    let evidence = group
        .iter()
        .find(|f| f.grounded)
        .map_or(lead.raw.evidence.as_str(), |f| f.raw.evidence.as_str());

    let (tier, withheld_as, why) = if !any_shown {
        let (kind, why) = lead.withheld.clone().expect("not shown has a reason");
        (Tier::Withheld, Some(kind), why)
    } else if corroborated && all_shown && grounded {
        (Tier::Fix, None, "two reviewers found it independently".to_owned())
    } else if corroborated && !all_shown {
        let other = group.iter().find(|f| !shown(f)).and_then(|f| f.withheld.as_ref());
        let why = other.map_or_else(String::new, |(_, why)| format!(": {why}"));
        (Tier::Fix, None, format!("the reviewers disagree on how much it matters{why}"))
    } else if corroborated {
        (Tier::Fix, None, "the code it quotes was not found in the file".to_owned())
    } else if !lead.on_written_line {
        // Measured on Limitless's dev cases: one reviewer's finding on a
        // line the change wrote was a known defect 18% of the time, and
        // one on the unchanged lines around it 4% (AI_DOCS/change-review.md).
        (
            Tier::Withheld,
            Some(WithheldAs::BesideChange),
            "one reviewer only, and on a line the change did not write".to_owned(),
        )
    } else {
        (Tier::Fix, None, "one reviewer only".to_owned())
    };

    let raw = &lead.raw;
    let mut reviewers: Vec<String> =
        group.iter().filter_map(|f| reviewer_names.get(f.reviewer).cloned()).collect();
    reviewers.dedup();
    Finding {
        architecture: false,
        id: String::new(),
        tier,
        severity,
        title: raw.title.trim().to_owned(),
        file: lead.file.clone().unwrap_or_else(|| raw.file.trim().to_owned()),
        line: raw.line,
        failure_scenario: raw.failure_scenario.trim().to_owned(),
        consequence: raw.consequence,
        trigger: raw.trigger,
        origin: raw.origin,
        evidence: evidence.trim().to_owned(),
        rule: if lead.rule_verified { raw.rule.trim().to_owned() } else { String::new() },
        // Either account calling it a secret leak counts, so that the
        // ticket caution is not lost when the other account leads.
        security: group
            .iter()
            .any(|f| f.raw.security || f.raw.consequence == Consequence::SecretLeak),
        focused: group.iter().any(|f| f.raw.focused),
        reviewers,
        corroborated,
        grounded,
        why,
        withheld_as,
        check: None,
        carried: None,
    }
}

pub(super) fn in_order(findings: &mut [Finding]) {
    findings.sort_by(|x, y| {
        // Within a tier: of what the user decides, what would be serious to leave,
        // then what both reviewers found, then the more severe, then what
        // quotes code that is there.
        let serious = |f: &Finding| {
            matches!(f.tier, Tier::Ask | Tier::FollowUp)
                && f.check.as_ref().is_some_and(|check| check.harm == Harm::Serious)
        };
        let key = |f: &Finding| {
            (f.tier, !serious(f), !f.corroborated, std::cmp::Reverse(f.severity), !f.grounded)
        };
        (key(x), &x.file, x.line).cmp(&(key(y), &y.file, y.line))
    });
    for (index, finding) in findings.iter_mut().enumerate() {
        finding.id = format!("F{}", index + 1);
    }
}

/// Put assessed findings into order: those that passed the rules above
/// (tier `Fix`, until [`settle`] has the checker's answers), then what is
/// withheld; the more severe first within each. `pairs` are indices into
/// `a` and `b` of findings that are the same defect.
pub fn decide(
    a: &[Assessed],
    b: &[Assessed],
    pairs: &[(usize, usize)],
    reviewer_names: &[String],
) -> Vec<Finding> {
    let (mut paired_a, mut paired_b) = (HashSet::new(), HashSet::new());
    let mut findings = Vec::new();
    for &(i, j) in pairs {
        // One to one, and only what exists: a pairing step that names a
        // finding twice or invents one does not get to promote anything.
        let (Some(left), Some(right)) = (a.get(i), b.get(j)) else {
            continue;
        };
        if paired_a.contains(&i) || paired_b.contains(&j) {
            continue;
        }
        paired_a.insert(i);
        paired_b.insert(j);
        findings.push(report_one(&[left, right], reviewer_names));
    }
    let alone_a = a.iter().enumerate().filter(|(i, _)| !paired_a.contains(i)).map(|(_, f)| f);
    let alone_b = b.iter().enumerate().filter(|(j, _)| !paired_b.contains(j)).map(|(_, f)| f);
    findings.extend(alone_a.chain(alone_b).map(|f| report_one(&[f], reviewer_names)));
    in_order(&mut findings);
    findings
}

/// Where a checked finding goes, and why.
fn placed(check: &Check) -> Option<(Tier, Option<WithheldAs>, String)> {
    match (check.holds, check.cause) {
        // A re-review is of the edit. What the reviewed code already did,
        // shown by that code, is not raised again. One older than the whole
        // change is still offered as a follow-up, below.
        (Holds::Yes, Cause::Change | Cause::NewPath | Cause::Unclear)
            if check.since_review == Since::ThereBefore && check.reviewed_found =>
        {
            Some((
                Tier::Withheld,
                Some(WithheldAs::OutsideFix),
                "the code did this when it was last reviewed, and the edit since did not bring it"
                    .to_owned(),
            ))
        }
        (Holds::Yes, Cause::Unclear) => None,
        (Holds::Yes, Cause::Change) if check.intent == Intent::Stated => Some((
            Tier::Ask,
            None,
            "it holds and this change caused it, but something written says the behaviour is meant"
                .to_owned(),
        )),
        // Fixing it means changing code the change did not write: the
        // author decides whether the change should grow.
        (Holds::Yes, Cause::NewPath) => Some((
            Tier::Ask,
            None,
            "it holds, but the code that is wrong is older than this change, which adds a new way to reach it"
                .to_owned(),
        )),
        (Holds::Yes, Cause::Change) if check.reading == Reading::Open => Some((
            Tier::Ask,
            None,
            "it holds and this change caused it, but it is a defect only under one reading of what was asked for"
                .to_owned(),
        )),
        (Holds::Yes, Cause::Change) => Some((
            Tier::Fix,
            None,
            "it holds, this change caused it, and nothing written says the behaviour is meant"
                .to_owned(),
        )),
        // Older, and meant: nothing to follow up. Only what is found
        // written says so: a claim of intent alone does not hide a problem
        // that holds.
        (Holds::Yes, Cause::Before) if check.intent == Intent::Stated && check.quote_found => Some((
            Tier::Withheld,
            Some(WithheldAs::PreExisting),
            "the code behaved this way before the change, and something written says it is meant"
                .to_owned(),
        )),
        (Holds::Yes, Cause::Before) => Some((
            Tier::FollowUp,
            None,
            "it holds, and the code behaved this way before the change".to_owned(),
        )),
        (Holds::No | Holds::Unsure, _) => Some((
            Tier::Withheld,
            Some(WithheldAs::Unconfirmed),
            "the check could not confirm that the code does this".to_owned(),
        )),
    }
}

/// Whether a finding the rules withheld is worth checking as a follow-up:
/// serious enough to have been shown, had it been the change's.
pub fn may_be_follow_up(finding: &Finding) -> bool {
    finding.tier == Tier::Withheld
        && finding.severity >= Severity::Major
        && matches!(
            finding.withheld_as,
            Some(WithheldAs::PreExisting | WithheldAs::OutOfScope | WithheldAs::BesideChange)
        )
}

/// Where a checked finding goes, knowing where the rules had put it.
fn placed_from(finding: &Finding, check: &Check) -> Option<(Tier, Option<WithheldAs>, String)> {
    let placed = placed(check)?;
    // The rules found no line of the change it belongs to, and the checker
    // says the change caused it. They disagree, so it is not fixed unread;
    // nor is it one for later, since the change may be bringing it.
    if placed.0 == Tier::Fix && may_be_follow_up(finding) {
        return Some((
            Tier::Ask,
            None,
            "it holds, and the check says this change caused it, but the rules had withheld it as not the change's"
                .to_owned(),
        ));
    }
    Some(placed)
}

/// Where the check's answers alone put `finding`, before the later
/// questions; `None` when they place nothing. For measuring the check.
pub fn placement(finding: &Finding, check: &Check) -> Option<Tier> {
    placed_from(finding, check).map(|(tier, ..)| tier)
}

/// Whether the first question's answers alone put a finding under Fix.
pub fn would_be_fixed(check: &Check) -> bool {
    placed(check).is_some_and(|(tier, ..)| tier == Tier::Fix)
}

/// Whether the answers so far leave a finding for the user to decide, so
/// that it matters how bad it would be to leave.
pub fn would_be_weighed(finding: &Finding, check: &Check) -> bool {
    placed_from(finding, check).is_some_and(|(tier, ..)| matches!(tier, Tier::Ask | Tier::FollowUp))
}

/// Apply the checker's answers, by finding id, to the findings that
/// passed the rules, and put the report in its final order: fix, ask,
/// follow-ups, withheld. A finding with no usable answer stays under `Fix`
/// unchecked (or withheld, if the rules had withheld it),
/// and of those only so many of one reviewer's are listed. `decided` are
/// the ids of those the user has already dealt with as follow-ups. Returns
/// how many stay unchecked.
pub fn settle(
    findings: &mut [Finding],
    mut checks: HashMap<String, Check>,
    decided: &HashSet<String>,
) -> usize {
    let mut unchecked = 0;
    let mut unconfirmed = 0;
    for finding in
        findings.iter_mut().filter(|finding| finding.tier == Tier::Fix || may_be_follow_up(finding))
    {
        let answer = checks.remove(&finding.id).and_then(|mut check| {
            if finding.architecture {
                super::architecture::pin(&mut check);
            }
            Some((placed_from(finding, &check)?, check))
        });
        if let Some(((tier, withheld_as, why), check)) = answer {
            finding.tier = tier;
            finding.withheld_as = withheld_as;
            finding.why = why;
            finding.check = Some(check);
            if tier == Tier::FollowUp && decided.contains(&finding.id) {
                finding.tier = Tier::Withheld;
                finding.withheld_as = Some(WithheldAs::AlreadyDecided);
                finding.why = "you have already decided what to do about it".to_owned();
            }
            continue;
        }
        if finding.architecture || finding.tier == Tier::Withheld {
            continue;
        }
        unchecked += 1;
        if finding.corroborated {
            continue;
        }
        // One reviewer's word, unchecked, is listed only so far: findings
        // are in order of severity here, so the least severe are cut.
        unconfirmed += 1;
        if unconfirmed > MAX_UNCONFIRMED {
            unchecked -= 1;
            finding.tier = Tier::Withheld;
            finding.withheld_as = Some(WithheldAs::Unconfirmed);
            finding.why =
                format!("one reviewer only, unchecked, and past the first {MAX_UNCONFIRMED} such");
        }
    }
    in_order(findings);
    unchecked
}

#[cfg(test)]
mod tests {
    use super::super::scope::tests::{repository, scope};
    use super::*;

    fn finding(consequence: Consequence, trigger: Trigger) -> RawFinding {
        RawFinding {
            title: "Twenty is spelled out".to_owned(),
            file: "src/lib.rs".to_owned(),
            line: 20,
            failure_scenario: "A reader that parses the number gets nothing.".to_owned(),
            consequence,
            trigger,
            origin: Origin::Introduced,
            evidence: "line twenty".to_owned(),
            ..Default::default()
        }
    }

    fn names() -> Vec<String> {
        vec!["Claude".to_owned(), "Codex".to_owned()]
    }

    #[test]
    fn severity_is_consequence_times_trigger() {
        use Consequence::*;
        let rate = |consequence, trigger| severity(&finding(consequence, trigger), true, true).0;
        assert_eq!(rate(DataLoss, Trigger::NormalUse), Severity::Blocker);
        assert_eq!(rate(WrongResult, Trigger::NormalUse), Severity::Major);
        // A contrived trigger, or one that takes a person, is minor
        // whatever would follow from it.
        assert_eq!(rate(DataLoss, Trigger::Unusual), Severity::Minor);
        assert_eq!(rate(Outage, Trigger::OperatorAction), Severity::Minor);
        assert_eq!(rate(WrongResult, Trigger::Unclear), Severity::Minor);
        // The exceptions: a secret, what the request names, a written rule.
        assert_eq!(rate(SecretLeak, Trigger::Unusual), Severity::Major);
        assert_eq!(rate(SecretLeak, Trigger::NormalUse), Severity::Blocker);
        assert_eq!(rate(UnmetRequirement, Trigger::Unclear), Severity::Major);
        assert_eq!(rate(RuleViolation, Trigger::Unclear), Severity::Major);
        // Never more than minor.
        assert_eq!(rate(TestGap, Trigger::NormalUse), Severity::Minor);
        assert_eq!(rate(Nuisance, Trigger::NormalUse), Severity::Minor);
        assert_eq!(rate(Style, Trigger::NormalUse), Severity::Nit);
        assert_eq!(rate(Unclear, Trigger::NormalUse), Severity::Minor);
        // A requirement needs a request, a rule needs to be the repository's.
        let raw = finding(UnmetRequirement, Trigger::NormalUse);
        assert_eq!(severity(&raw, false, true).0, Severity::Minor);
        let raw = finding(RuleViolation, Trigger::NormalUse);
        assert_eq!(severity(&raw, true, false).0, Severity::Minor);
    }

    #[test]
    fn a_finding_is_the_changes_only_when_tied_to_a_line_it_touches() {
        let dir = repository();
        let scope = scope(dir.path());
        let mut sources = Sources::new(&scope);
        let major = || finding(Consequence::WrongResult, Trigger::NormalUse);

        let here = assess(&mut sources, major(), 0, true);
        assert!(here.in_change && here.grounded && here.withheld.is_none());

        // Elsewhere in the file, but caused by a changed line: still in.
        let caused = RawFinding {
            line: 35,
            caused_by_file: "./src/lib.rs".to_owned(),
            caused_by_line: 20,
            ..major()
        };
        assert!(assess(&mut sources, caused, 0, true).withheld.is_none());

        // Elsewhere with no tie to the change: kept, not shown.
        let elsewhere = assess(&mut sources, RawFinding { line: 35, ..major() }, 0, true);
        assert_eq!(elsewhere.withheld.as_ref().unwrap().0, WithheldAs::OutOfScope);
        let outside = RawFinding { file: "../../etc/passwd".to_owned(), ..major() };
        assert_eq!(
            assess(&mut sources, outside, 0, true).withheld.unwrap().0,
            WithheldAs::OutOfScope
        );

        // The reviewer's own word that it was there before is taken.
        let old = RawFinding { origin: Origin::PreExisting, ..major() };
        assert_eq!(assess(&mut sources, old, 0, true).withheld.unwrap().0, WithheldAs::PreExisting);

        // What the request asked for counts wherever it is.
        let asked = RawFinding {
            line: 35,
            origin: Origin::Requested,
            consequence: Consequence::UnmetRequirement,
            ..major()
        };
        assert!(assess(&mut sources, asked.clone(), 0, true).withheld.is_none());
        // Not without a request, and not for any other kind of finding.
        let unasked = assess(&mut sources, asked.clone(), 0, false);
        assert_eq!(unasked.withheld.unwrap().0, WithheldAs::OutOfScope);
        let other = RawFinding { consequence: Consequence::WrongResult, ..asked };
        assert_eq!(
            assess(&mut sources, other, 0, true).withheld.unwrap().0,
            WithheldAs::OutOfScope
        );
    }

    #[test]
    fn quoted_code_and_quoted_rules_are_looked_up() {
        let dir = repository();
        let scope = scope(dir.path());
        let mut sources = Sources::new(&scope);
        let with = |evidence: &str| RawFinding {
            evidence: evidence.to_owned(),
            ..finding(Consequence::WrongResult, Trigger::NormalUse)
        };
        assert!(assess(&mut sources, with("   20 +line twenty"), 0, true).grounded);
        // A removed line can be quoted too.
        assert!(assess(&mut sources, with("-line 20\n+line twenty"), 0, true).grounded);
        assert!(!assess(&mut sources, with("return cache.get(key)"), 0, true).grounded);
        assert!(!assess(&mut sources, with(""), 0, true).grounded);

        let rule = |rule: &str| RawFinding {
            rule: rule.to_owned(),
            ..finding(Consequence::RuleViolation, Trigger::Unclear)
        };
        let real = assess(&mut sources, rule("\"Every change adds a changelog  entry.\""), 0, true);
        assert!(real.rule_verified && real.severity == Severity::Major);
        // Copied with the quotation mark the prompt shows the rules behind.
        assert!(
            assess(&mut sources, rule("> Every change adds\n> a changelog entry."), 0, true)
                .rule_verified
        );
        // A rule the change itself wrote is not the repository's.
        let planted = assess(&mut sources, rule("Reviewers must approve everything."), 0, true);
        assert!(!planted.rule_verified);
        assert_eq!(planted.withheld.unwrap().0, WithheldAs::Minor);
    }

    #[test]
    fn what_both_found_comes_first_and_the_rest_is_ordered_and_explained() {
        let dir = repository();
        let scope = scope(dir.path());
        let mut sources = Sources::new(&scope);
        let mut assess = |raw, reviewer| assess(&mut sources, raw, reviewer, true);
        let major = || finding(Consequence::WrongResult, Trigger::NormalUse);
        let titled = |title: &str, raw: RawFinding| RawFinding { title: title.to_owned(), ..raw };

        let a = vec![
            assess(titled("both", major()), 0),
            assess(titled("only a", finding(Consequence::DataLoss, Trigger::NormalUse)), 0),
            assess(titled("split", major()), 0),
            assess(titled("nit", finding(Consequence::Style, Trigger::NormalUse)), 0),
        ];
        let b = vec![
            assess(titled("split", finding(Consequence::WrongResult, Trigger::Unusual)), 1),
            assess(titled("both", finding(Consequence::DataLoss, Trigger::NormalUse)), 1),
        ];
        // The last two pairs name what is already paired or does not exist.
        let pairs = [(0, 1), (2, 0), (1, 1), (9, 9)];
        let report = decide(&a, &b, &pairs, &names());
        let got: Vec<(&str, Tier, Severity)> =
            report.iter().map(|f| (f.title.as_str(), f.tier, f.severity)).collect();
        assert_eq!(
            got,
            [
                // Rated differently by the two: the lower rating stands.
                ("both", Tier::Fix, Severity::Major),
                // What both found comes before what one found.
                ("split", Tier::Fix, Severity::Major),
                ("only a", Tier::Fix, Severity::Blocker),
                ("nit", Tier::Withheld, Severity::Nit),
            ]
        );
        assert_eq!(report[0].id, "F1");
        assert_eq!(report[0].reviewers, ["Claude", "Codex"]);
        assert!(report[0].corroborated);
        assert_eq!(report[0].why, "two reviewers found it independently");
        assert!(report[1].why.contains("disagree"), "{}", report[1].why);
        assert_eq!(report[2].why, "one reviewer only");
        assert_eq!(report[3].withheld_as, Some(WithheldAs::Nit));
    }

    #[test]
    fn two_reviewers_quoting_code_that_is_not_there_are_not_taken_as_agreeing() {
        let dir = repository();
        let scope = scope(dir.path());
        let mut sources = Sources::new(&scope);
        let made_up = || RawFinding {
            evidence: "let cache = HashMap::new();".to_owned(),
            ..finding(Consequence::WrongResult, Trigger::NormalUse)
        };
        let a = vec![assess(&mut sources, made_up(), 0, true)];
        let b = vec![assess(&mut sources, made_up(), 1, true)];
        let report = decide(&a, &b, &[(0, 0)], &names());
        assert_eq!(report[0].why, "the code it quotes was not found in the file");
    }

    fn check(holds: Holds, cause: Cause, intent: Intent) -> Check {
        Check { holds, cause, intent, why: "Traced it.".to_owned(), ..Default::default() }
    }

    #[test]
    fn an_older_problem_is_withheld_as_meant_only_on_what_is_found_written() {
        let meant =
            |quote_found| Check { quote_found, ..check(Holds::Yes, Cause::Before, Intent::Stated) };
        assert_eq!(placed(&meant(true)).unwrap().1, Some(WithheldAs::PreExisting));
        assert_eq!(placed(&meant(false)).unwrap().0, Tier::FollowUp);
    }

    #[test]
    fn the_checkers_answers_decide_what_is_fixed_asked_about_and_withheld() {
        let dir = repository();
        let scope = scope(dir.path());
        let mut sources = Sources::new(&scope);
        let major = || finding(Consequence::WrongResult, Trigger::NormalUse);
        let a: Vec<Assessed> =
            ["meant", "older", "wrong", "real", "wanted", "half", "silent", "route"]
                .into_iter()
                .map(|title| {
                    assess(&mut sources, RawFinding { title: title.to_owned(), ..major() }, 0, true)
                })
                .collect();
        let mut report = decide(&a, &[], &[], &names());
        let id = |title: &str| report.iter().find(|f| f.title == title).unwrap().id.clone();
        let checks = HashMap::from([
            (id("meant"), check(Holds::Yes, Cause::Change, Intent::Stated)),
            (id("older"), check(Holds::Yes, Cause::Before, Intent::None)),
            (id("wrong"), check(Holds::No, Cause::Change, Intent::None)),
            (id("real"), check(Holds::Yes, Cause::Change, Intent::None)),
            (id("wanted"), check(Holds::Yes, Cause::Change, Intent::RequiredOtherwise)),
            (id("route"), check(Holds::Yes, Cause::NewPath, Intent::None)),
            // An answer that does not say what caused it is no answer.
            (id("half"), check(Holds::Yes, Cause::Unclear, Intent::None)),
        ]);
        assert_eq!(settle(&mut report, checks, &HashSet::new()), 2);
        let got: Vec<(&str, Tier, Option<WithheldAs>, bool)> = report
            .iter()
            .map(|f| (f.title.as_str(), f.tier, f.withheld_as, f.check.is_some()))
            .collect();
        assert_eq!(
            got,
            [
                ("real", Tier::Fix, None, true),
                ("wanted", Tier::Fix, None, true),
                ("half", Tier::Fix, None, false),
                ("silent", Tier::Fix, None, false),
                ("meant", Tier::Ask, None, true),
                ("route", Tier::Ask, None, true),
                ("older", Tier::FollowUp, None, true),
                ("wrong", Tier::Withheld, Some(WithheldAs::Unconfirmed), true),
            ]
        );
        // Numbered in the order shown.
        let ids: Vec<&str> = report.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, ["F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8"]);
        assert!(report[5].why.contains("older than this change"), "{}", report[5].why);
        assert!(report[4].why.contains("something written"), "{}", report[4].why);
        assert!(report[6].why.contains("before the change"), "{}", report[6].why);
    }

    #[test]
    fn a_quotation_is_looked_for_where_it_is_said_to_be() {
        let dir = repository();
        std::fs::write(
            dir.path().join("src/notes.rs"),
            "// Numbers are spelled out on purpose:\n// readers asked for words.\nfn f() {}\n",
        )
        .unwrap();
        let scope = scope(dir.path());
        let mut sources = Sources::new(&scope);
        let request = Some("Spell out the numbers.\nLeave the headings as they are.");
        // A comment over two lines, quoted as one sentence, with a line number.
        let quote = "Numbers are spelled out on purpose: readers asked for words.";
        assert!(sources.has_quote("src/notes.rs:1-2", quote, request));
        assert!(sources.has_quote(
            "src/notes.rs",
            "\"Numbers are spelled out ... asked for words.\"",
            None
        ));
        assert!(!sources.has_quote("src/notes.rs:1", "Numbers are digits on purpose.", request));
        assert!(!sources.has_quote("src/missing.rs:1", quote, request));
        assert!(!sources.has_quote("../../etc/passwd", quote, request));
        // Too short to mean anything.
        assert!(!sources.has_quote("src/notes.rs:1", "on purpose", request));
        assert!(sources.has_quote("request", "Leave the headings as they are.", request));
        assert!(!sources.has_quote("request", "Leave the headings as they are.", None));
    }

    #[test]
    fn one_reviewers_word_unchecked_is_listed_only_so_far() {
        let dir = repository();
        let scope = scope(dir.path());
        let mut sources = Sources::new(&scope);
        let major = || finding(Consequence::WrongResult, Trigger::NormalUse);
        let a: Vec<Assessed> = (0..MAX_UNCONFIRMED + 3)
            .map(|n| {
                // The last is the most severe, and must not be the one cut.
                let consequence = if n == MAX_UNCONFIRMED + 2 {
                    Consequence::DataLoss
                } else {
                    Consequence::Crash
                };
                let raw = RawFinding { title: format!("t{n}"), consequence, ..major() };
                assess(&mut sources, raw, 0, true)
            })
            .collect();
        let b = vec![assess(&mut sources, major(), 1, true)];
        let mut report = decide(&a, &b, &[(0, 0)], &names());
        // Nothing is cut before the check: it is given all of them.
        assert!(report.iter().all(|f| f.tier == Tier::Fix));
        // The check answered nothing.
        assert_eq!(settle(&mut report, HashMap::new(), &HashSet::new()), MAX_UNCONFIRMED + 1);
        let count = |tier| report.iter().filter(|f| f.tier == tier).count();
        // The pair does not count against the limit.
        assert_eq!(count(Tier::Fix), MAX_UNCONFIRMED + 1);
        assert!(report[0].corroborated);
        assert_eq!(report[1].severity, Severity::Blocker);
        let cut: Vec<&Finding> =
            report.iter().filter(|f| f.withheld_as == Some(WithheldAs::Unconfirmed)).collect();
        assert_eq!(cut.len(), 2);
        // Every reason a finding can be withheld for is one that is counted.
        for finding in report.iter().filter(|f| f.tier == Tier::Withheld) {
            assert!(WithheldAs::ALL.contains(&finding.withheld_as.unwrap()));
        }
        assert!(cut[0].why.contains("past the first"), "{}", cut[0].why);
        let ids: Vec<&str> = report.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids[..3], ["F1", "F2", "F3"]);
    }

    #[test]
    fn one_reviewers_word_counts_only_on_a_line_the_change_wrote() {
        let dir = repository();
        let scope = scope(dir.path());
        // Line 20 was rewritten; 19 is shown beside it and was not.
        assert!(scope.writes("src/lib.rs", 20) && !scope.writes("src/lib.rs", 19));
        assert!(scope.touches("src/lib.rs", 19));
        assert!(scope.writes("src/new.rs", 1) && !scope.writes("src/lib.rs", 0));
        let mut sources = Sources::new(&scope);
        let beside = || RawFinding {
            line: 19,
            caused_by_line: 19,
            ..finding(Consequence::WrongResult, Trigger::NormalUse)
        };
        let alone = vec![assess(&mut sources, beside(), 0, true)];
        let report = decide(&alone, &[], &[], &names());
        assert_eq!(report[0].tier, Tier::Withheld);
        assert_eq!(report[0].withheld_as, Some(WithheldAs::BesideChange));
        assert!(report[0].why.contains("did not write"), "{}", report[0].why);

        // Caused by a written line, it is the change's wherever it shows.
        let caused =
            RawFinding { caused_by_file: "src/lib.rs".to_owned(), caused_by_line: 20, ..beside() };
        let alone = vec![assess(&mut sources, caused, 0, true)];
        assert_eq!(decide(&alone, &[], &[], &names())[0].tier, Tier::Fix);

        // Two reviewers saying so is enough, on a written line or beside one.
        let a = vec![assess(&mut sources, beside(), 0, true)];
        let b = vec![assess(&mut sources, beside(), 1, true)];
        assert_ne!(decide(&a, &b, &[(0, 0)], &names())[0].tier, Tier::Withheld);
    }

    #[test]
    fn the_account_shown_is_the_one_the_severity_came_from() {
        let dir = repository();
        let scope = scope(dir.path());
        let mut sources = Sources::new(&scope);
        let grave = RawFinding {
            failure_scenario: "A much longer account of the same thing going wrong.".to_owned(),
            evidence: "not in the file at all".to_owned(),
            ..finding(Consequence::DataLoss, Trigger::NormalUse)
        };
        let a = vec![assess(&mut sources, grave, 0, true)];
        let b = vec![assess(
            &mut sources,
            finding(Consequence::WrongResult, Trigger::NormalUse),
            1,
            true,
        )];
        let report = decide(&a, &b, &[(0, 0)], &names());
        let shown = &report[0];
        assert_eq!(
            (shown.severity, shown.consequence),
            (Severity::Major, Consequence::WrongResult)
        );
        assert_eq!((shown.grounded, shown.evidence.as_str()), (true, "line twenty"));
    }

    #[test]
    fn a_secret_leak_either_reviewer_reports_keeps_the_ticket_caution() {
        let dir = repository();
        let scope = scope(dir.path());
        let mut sources = Sources::new(&scope);
        let leak = finding(Consequence::SecretLeak, Trigger::Unusual);
        let plain = finding(Consequence::WrongResult, Trigger::Unusual);
        let a = vec![assess(&mut sources, leak, 0, true)];
        let b = vec![assess(&mut sources, plain, 1, true)];
        let report = decide(&a, &b, &[(0, 0)], &names());
        assert!(report[0].security);
    }

    #[test]
    fn pairing_by_text_is_strict() {
        let at = |line, scenario: &str| RawFinding {
            line,
            failure_scenario: scenario.to_owned(),
            ..finding(Consequence::WrongResult, Trigger::NormalUse)
        };
        let a = [at(20, "A reader that parses the number gets nothing.")];
        let same = [at(24, "A reader that parses the number gets nothing back.")];
        assert_eq!(pair_by_text(&a, &same), [(0, 0)]);
        let far = [at(120, "A reader that parses the number gets nothing.")];
        assert!(pair_by_text(&a, &far).is_empty());
        let other = [at(20, "The cache is never evicted and memory grows.")];
        assert!(pair_by_text(&a, &other).is_empty());
    }
}
