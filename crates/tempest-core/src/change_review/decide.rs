//! From what reviewers reported to what the author is shown. No model
//! takes part: the same facts always give the same severity and the same
//! place in the report.
//!
//! - Severity is consequence × trigger (the rubric approved for
//!   Limitless's review evals, with its wording made general).
//! - A finding counts as part of the change only when it is tied to a
//!   line the change touches. Otherwise it is kept, and not shown.
//! - Must-fix takes two reviewers finding the same defect on their own.
//!   One reviewer's word is "worth a look".
//!
//! Nothing is deleted on the way: a finding that is not shown is withheld
//! with its reason, and can be asked for.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use super::scope::{ChangeScope, relative_path};
use super::{Consequence, Finding, Origin, RawFinding, Severity, Tier, Trigger, WithheldAs};
use crate::pr::understanding::{normalize_ws, strip_quote_marks};

/// A quoted line shorter than this says too little to be looked for.
const MIN_EVIDENCE_CHARS: usize = 6;
const MIN_RULE_CHARS: usize = 12;
/// How many findings that only one reviewer reported are shown.
pub const MAX_UNCONFIRMED: usize = 5;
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

fn words(finding: &RawFinding) -> HashSet<String> {
    format!("{} {}", finding.title, finding.failure_scenario)
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.len() > 2)
        .map(str::to_lowercase)
        .collect()
}

/// Pair findings without a model, for when the pairing step fails: the
/// same file, lines close together, and much the same words. Strict on
/// purpose, since a wrong pair would promote a finding to must-fix.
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
        (Tier::MustFix, None, "two reviewers found it independently".to_owned())
    } else if corroborated && !all_shown {
        let other = group.iter().find(|f| !shown(f)).and_then(|f| f.withheld.as_ref());
        let why = other.map_or_else(String::new, |(_, why)| format!(": {why}"));
        (Tier::WorthALook, None, format!("the reviewers disagree on how much it matters{why}"))
    } else if corroborated {
        (Tier::WorthALook, None, "the code it quotes was not found in the file".to_owned())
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
        (Tier::WorthALook, None, "one reviewer only".to_owned())
    };

    let raw = &lead.raw;
    let mut reviewers: Vec<String> =
        group.iter().filter_map(|f| reviewer_names.get(f.reviewer).cloned()).collect();
    reviewers.dedup();
    Finding {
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
        security: group.iter().any(|f| f.raw.security),
        reviewers,
        corroborated,
        grounded,
        why,
        withheld_as,
    }
}

/// Put assessed findings into the report's order: must-fix, worth a look,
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
    findings.sort_by(|x, y| {
        // Within a tier: what both reviewers found, then the more
        // severe, then what quotes code that is there.
        let key =
            |f: &Finding| (f.tier, !f.corroborated, std::cmp::Reverse(f.severity), !f.grounded);
        (key(x), &x.file, x.line).cmp(&(key(y), &y.file, y.line))
    });
    // One reviewer's word is shown only so far: past a handful, a list of
    // unconfirmed findings costs the author more than it gives.
    let mut unconfirmed = 0;
    for finding in &mut findings {
        if finding.tier == Tier::WorthALook && !finding.corroborated {
            unconfirmed += 1;
            if unconfirmed > MAX_UNCONFIRMED {
                finding.tier = Tier::Withheld;
                finding.withheld_as = Some(WithheldAs::Unconfirmed);
                finding.why = format!(
                    "one reviewer only, and past the first {MAX_UNCONFIRMED} such findings"
                );
            }
        }
    }
    findings.sort_by_key(|finding| finding.tier);
    for (index, finding) in findings.iter_mut().enumerate() {
        finding.id = format!("F{}", index + 1);
    }
    findings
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
    fn must_fix_takes_two_reviewers_and_the_rest_is_ordered_and_explained() {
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
                ("both", Tier::MustFix, Severity::Major),
                // What both found comes before what one found.
                ("split", Tier::WorthALook, Severity::Major),
                ("only a", Tier::WorthALook, Severity::Blocker),
                ("nit", Tier::Withheld, Severity::Nit),
            ]
        );
        assert_eq!(report[0].id, "F1");
        assert_eq!(report[0].reviewers, ["Claude", "Codex"]);
        assert!(report[0].corroborated);
        assert!(report[1].why.contains("disagree"), "{}", report[1].why);
        assert_eq!(report[2].why, "one reviewer only");
        assert_eq!(report[3].withheld_as, Some(WithheldAs::Nit));
    }

    #[test]
    fn two_reviewers_quoting_code_that_is_not_there_do_not_make_a_must_fix() {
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
        assert_eq!(report[0].tier, Tier::WorthALook);
    }

    #[test]
    fn one_reviewers_word_is_shown_only_so_far() {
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
        let report = decide(&a, &b, &[(0, 0)], &names());
        let count = |tier| report.iter().filter(|f| f.tier == tier).count();
        // The pair does not count against the limit.
        assert_eq!(count(Tier::MustFix), 1);
        assert_eq!(count(Tier::WorthALook), MAX_UNCONFIRMED);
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
        assert_eq!(decide(&alone, &[], &[], &names())[0].tier, Tier::WorthALook);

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
