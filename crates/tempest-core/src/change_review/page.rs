//! A review as a page the author reads in the app: Markdown, shown in the
//! Markdown viewer. The same three parts as the command line prints: what
//! to fix, what to ask about first, and a count of the rest.

use std::fmt::Write as _;
use std::path::PathBuf;

use super::{
    Cause, Check, CitationProvenance, Finding, Harm, Intent, REVIEWS_DIR, ReviewReport,
    StageExecution, Standing, Tier, WithheldAs, progress,
};
use crate::config::{Paths, write_atomic_private_under};

/// Reviewers' words on one line, with nothing in them read as markup.
pub(super) fn inline(text: &str) -> String {
    let mut out = String::new();
    for ch in text.split_whitespace().collect::<Vec<_>>().join(" ").chars() {
        match ch {
            '<' => out.push_str("&lt;"),
            '\\' | '`' | '*' | '_' | '[' | ']' | '#' | '|' | '!' => {
                out.push('\\');
                out.push(ch);
            }
            other => out.push(other),
        }
    }
    out
}

fn finding(page: &mut String, finding: &Finding) {
    let place = if finding.line > 0 {
        format!("{}:{}", finding.file, finding.line)
    } else {
        finding.file.clone()
    };
    let _ = writeln!(
        page,
        "### {} · {} · {}\n\n`{}`\n\n{}\n",
        finding.id,
        finding.severity.as_str(),
        inline(&finding.title),
        place.replace('`', "'"),
        inline(&finding.failure_scenario),
    );
    if !finding.rule.is_empty() {
        let _ = writeln!(page, "Rule: {}\n", inline(&finding.rule));
    }
    if finding.grounded && !finding.evidence.trim().is_empty() {
        // A fence the quoted code cannot close.
        let _ =
            writeln!(page, "~~~~~~\n{}\n~~~~~~\n", finding.evidence.replace("~~~~~~", "~~~~~ ~"));
    }
    let by = finding.reviewers.join(" and ");
    let _ = writeln!(page, "{}\n", inline(&found_by(finding, &by)));
    if let Some(check) = finding.check.as_ref().filter(|_| finding.tier == Tier::Ask) {
        let (quote, _) = asked_about(check);
        if !quote.is_empty() {
            let _ = writeln!(page, "> {}\n", inline(quote));
        }
        let _ = writeln!(page, "{}\n", inline(&written_at(check)));
    }
    if finding.tier != Tier::Fix
        && let Some(serious) = finding.check.as_ref().and_then(serious_if_left)
    {
        let _ = writeln!(page, "{}\n", inline(&serious));
    }
}

/// The line that says leaving a finding the user decides would be serious.
pub fn serious_if_left(check: &Check) -> Option<String> {
    (check.harm == Harm::Serious).then(|| {
        let why = super::standalone_harm_why(&check.harm_why);
        if why.is_empty() {
            "Serious if left".to_owned()
        } else {
            format!("Serious if left: {why}")
        }
    })
}

/// For a finding an earlier review made: where it comes from and how it
/// stands now.
pub fn carried_text(finding: &Finding) -> Option<String> {
    let carried = finding.carried.as_ref()?;
    let from = format!("{} of review {}", carried.id, carried.review);
    let why = carried.why.trim();
    let text = match carried.standing {
        Standing::Resolved => format!("Resolved since the last review ({from}): {why}"),
        Standing::StillPresent => format!("Still present after the fix ({from}): {why}"),
        Standing::CannotTell => format!(
            "Carried from the last review ({from}); whether it is resolved could not be told: {why}"
        ),
        Standing::Unchanged if matches!(finding.tier, Tier::Fix | Tier::Ask) => format!(
            "Carried from the last review ({from}): {} has not been edited since, so it was not checked again.",
            without_line_breaks(&finding.file)
        ),
        Standing::Unchanged => format!("Carried from the last review ({from})."),
    };
    let text = text.trim_end_matches(": ");
    Some(if text.ends_with(['.', '!', '?']) { text.to_owned() } else { format!("{text}.") })
}

/// What kind of review a report is of, in a sentence: a re-review with what
/// the round did, or the whole change and why.
pub fn round_text(report: &ReviewReport) -> Option<String> {
    let round = report.round.as_ref()?;
    if let Some(because) = &round.full_because {
        return Some(format!("The whole change was reviewed: {because}."));
    }
    let count =
        |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    Some(format!(
        "Re-review (round {}) of what was edited since review {}: {}, +{} -{}. Of that review's findings, {} resolved and {} still open. {}.",
        round.number,
        round.previous.as_deref().unwrap_or("?"),
        count(round.fix_files, "file", "files"),
        round.fix_additions,
        round.fix_deletions,
        round.resolved,
        round.still_open,
        count(round.new_findings, "new finding", "new findings"),
    ))
}

/// Who found it and what the check made of it, in a sentence or two.
pub fn found_by(finding: &Finding, by: &str) -> String {
    let found = found_by_alone(finding, by);
    match carried_text(finding) {
        Some(carried) => format!("{carried} {found}"),
        None => found,
    }
}

fn found_by_alone(finding: &Finding, by: &str) -> String {
    match (&finding.check, finding.tier) {
        (Some(check), Tier::Fix | Tier::Ask | Tier::FollowUp) if !check.why.trim().is_empty() => {
            format!("Found by {by}. Checked: {}", check.why.trim())
        }
        (Some(_), Tier::Fix | Tier::Ask | Tier::FollowUp) => format!("Found by {by}. Checked."),
        (None, Tier::Fix) => format!("Found by {by}. Not checked: {}.", finding.why),
        _ => format!("Found by {by}. Withheld because: {}.", finding.why),
    }
}

/// What a finding to ask about turns on: the passage quoted, and whether
/// it is the request read two ways and not a statement of intent.
pub fn asked_about(check: &Check) -> (&str, bool) {
    if check.intent == Intent::Stated {
        (check.quote.trim(), false)
    } else {
        (check.passage.trim(), true)
    }
}

/// Where what the checker quotes is written, whether it was found there,
/// and its informational provenance when recorded; for an open reading, the
/// reading under which the code is right.
pub fn written_at(check: &Check) -> String {
    let (quote, open) = asked_about(check);
    if quote.is_empty() && check.cause == Cause::NewPath {
        return "The code that is wrong is older than this change, which adds a new way to reach it. Fixing it means changing code the change did not write.".to_owned();
    }
    if quote.is_empty() && check.intent != Intent::Stated && check.reading == super::Reading::One {
        return "The rules had withheld it as not this change's, but the check says this change caused it.".to_owned();
    }
    let (source, found, provenance) = if open {
        (check.passage_source.trim(), check.passage_found, check.passage_provenance)
    } else {
        (check.source.trim(), check.quote_found, check.quote_provenance)
    };
    let place = if source.is_empty() { "somewhere" } else { source };
    let written = match (found, provenance) {
        (true, Some(CitationProvenance::Request)) => {
            if super::is_request_source(place) {
                format!("Written in {place}.")
            } else {
                format!("Written in the request ({place}).")
            }
        }
        (true, Some(CitationProvenance::Base)) => {
            format!("Written in {place} (already present at base).")
        }
        (true, Some(CitationProvenance::BaseRemoved)) => {
            format!("Written in {place} (present at base; removed in the reviewed version).")
        }
        (true, Some(CitationProvenance::ReviewedOnly)) => {
            format!("Written in {place} (only found in the reviewed version at this path).")
        }
        (true, Some(CitationProvenance::DiffSpan)) => {
            format!(
                "Matched across diff lines in {place} (not found intact in base or the reviewed file alone)."
            )
        }
        (true, Some(CitationProvenance::BaseUnavailable)) => {
            format!("Written in {place} (could not compare with base).")
        }
        (true, _) => format!("Written in {place}."),
        (false, Some(CitationProvenance::Unavailable)) => {
            format!(
                "Said to be written in {place}; that source was unavailable here, so it could not be checked."
            )
        }
        (false, _) => {
            format!(
                "Said to be written in {place}; the quotation was not found there, so check it."
            )
        }
    };
    if open && !check.other_reading.trim().is_empty() {
        format!("{written} Read another way, the code is right: {}", check.other_reading.trim())
    } else {
        written
    }
}

/// The reviewers by name, and the focused pass when it ran.
pub fn reviewers_line(report: &ReviewReport, reviewers: &[String]) -> String {
    if reviewers.is_empty() {
        return "none ran".to_owned();
    }
    let named = reviewers.join(", ");
    match &report.focused {
        Some(run) if run.error.is_none() => {
            format!("{named}; {} also tried to get past the change's filters", run.agent)
        }
        _ => named,
    }
}

/// `text` on one line: each line break, of any kind, a space, and nothing
/// else changed, so that a file name keeps its spaces.
pub fn without_line_breaks(text: &str) -> String {
    text.split(['\r', '\n', '\u{0B}', '\u{0C}', '\u{85}', '\u{2028}', '\u{2029}'])
        .collect::<Vec<_>>()
        .join(" ")
}

/// What a report with nothing to fix or ask about says, in two sentences.
pub fn empty_text(report: &ReviewReport) -> (&'static str, &'static str) {
    let follow_ups = report.in_tier(Tier::FollowUp).next().is_some();
    // One reviewer finding nothing is half a review.
    if report.reviewers.iter().any(|run| run.error.is_some()) {
        let first = if follow_ups {
            "Nothing to fix or ask about from the one reviewer that finished."
        } else {
            "No findings from the one reviewer that finished."
        };
        return (first, "Review again for a full review.");
    }
    if follow_ups {
        (
            "Nothing to fix or ask about.",
            "Nothing here needs fixing before a pull request; the follow-ups below are for the user to choose for.",
        )
    } else {
        ("No findings.", "Nothing here needs fixing before a pull request.")
    }
}

/// What the two lists are, as both the page and the command line say it.
pub const FIX: &str = "Each of these holds, comes from this change, and nothing written says the behaviour is meant. Fix what each describes and no more.";
pub const ASK: &str = "Each of these holds, but something written says the behaviour is meant, or it is a defect only under one reading of what was asked for, or the code that is wrong is older than this change, which only adds a new way to reach it, or the rules had withheld it as not this change's and the check says it is. Whether to change it is the author's decision, not one to make while fixing. Those that would be serious to leave come first and say so.";

pub const FOLLOW_UPS: &str = "Each of these holds, and this change did not cause it, so none needs to hold up a pull request. For each, choose a new session, a ticket, a fix here, or nothing; what you choose is remembered, and it is not raised again.";

/// Human-readable summary of which backend/model executed standing checks,
/// `Stage::Check`, and `Stage::Harm`, when recorded in the report.
pub fn stages_text(report: &ReviewReport) -> Option<String> {
    let stages = report.stages.as_ref()?;
    let describe = |exec: &StageExecution| {
        let model = exec.model.as_deref().map(|m| format!(" ({m})")).unwrap_or_default();
        let backend = match (exec.backend.as_str(), exec.fallback_reason.is_some()) {
            ("local_omlx", true) => "local oMLX + paid fallback",
            ("local_omlx", false) => "local oMLX",
            (_, true) => "paid fallback",
            (_, false) => "paid",
        };
        format!("{}{model} [{backend}]", exec.provider)
    };
    let mut parts = Vec::new();
    if let Some(standing) = &stages.standing {
        parts.push(format!("Standing: {}", describe(standing)));
    }
    if let Some(check) = &stages.check {
        parts.push(format!("Check: {}", describe(check)));
    }
    if let Some(harm) = &stages.harm {
        parts.push(format!("Harm: {}", describe(harm)));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// The report as Markdown. What it withheld is counted, not listed.
pub fn report_markdown(report: &ReviewReport) -> String {
    let short = |sha: &str| sha.chars().take(8).collect::<String>();
    let reviewers: Vec<String> = report
        .reviewers
        .iter()
        .map(|run| match &run.error {
            Some(_) => format!("{} (did not finish)", run.agent),
            None => run.agent.clone(),
        })
        .collect();
    let mut page = format!(
        "# Change review\n\n{} files, +{} −{} against `{}` ({}). Reviewers: {}.\n\n",
        report.files_changed,
        report.additions,
        report.deletions,
        report.base_name.replace('`', "'"),
        short(&report.base),
        reviewers_line(report, &reviewers),
    );
    if let Some(stages) = stages_text(report) {
        let _ = writeln!(page, "{}.\n", inline(&stages));
    }
    if let Some(round) = round_text(report) {
        let _ = writeln!(page, "{}\n", inline(&round));
    }
    let fix: Vec<&Finding> = report.in_tier(Tier::Fix).collect();
    let ask: Vec<&Finding> = report.in_tier(Tier::Ask).collect();
    if fix.is_empty() && ask.is_empty() {
        let (first, rest) = empty_text(report);
        let _ = writeln!(page, "**{first}** {rest}\n");
    }
    if !fix.is_empty() {
        let _ = writeln!(page, "## Fix ({})\n\n{FIX}\n", fix.len());
        fix.iter().for_each(|found| finding(&mut page, found));
    }
    if !ask.is_empty() {
        let _ = writeln!(page, "## Ask first ({})\n\n{ASK}\n", ask.len());
        ask.iter().for_each(|found| finding(&mut page, found));
    }
    let follow_ups: Vec<&Finding> = report.in_tier(Tier::FollowUp).collect();
    if !follow_ups.is_empty() {
        let _ = writeln!(page, "## Follow-ups ({})\n\n{FOLLOW_UPS}\n", follow_ups.len());
        follow_ups.iter().for_each(|found| finding(&mut page, found));
    }
    // Named, for the reader to see what the fix settled. They need nothing done.
    let resolved: Vec<&Finding> = report
        .findings
        .iter()
        .filter(|finding| finding.withheld_as == Some(WithheldAs::Resolved))
        .collect();
    if !resolved.is_empty() {
        let _ = writeln!(page, "## Resolved since the last review ({})\n", resolved.len());
        for found in &resolved {
            let why = found.carried.as_ref().map_or("", |carried| carried.why.trim());
            let _ = writeln!(
                page,
                "- {} (`{}`){}{}",
                inline(&found.title),
                without_line_breaks(&found.file).replace('`', "'"),
                if why.is_empty() { "" } else { ": " },
                inline(why),
            );
        }
        page.push('\n');
    }
    let counts = report.withheld_counts();
    if !counts.is_empty() {
        let counts: Vec<String> =
            counts.iter().map(|(kind, count)| format!("{count} {}", kind.label())).collect();
        let _ = writeln!(
            page,
            "## Not shown\n\n{}. `tempest review show {} --all` lists them.\n",
            counts.join(", "),
            report.id
        );
    }
    for note in &report.notes {
        let _ = writeln!(page, "> {}\n", inline(note));
    }
    page
}

/// Write the report's page beside the report, for the user alone to read.
pub fn save_page(paths: &Paths, report: &ReviewReport) -> Result<PathBuf, String> {
    write_atomic_private_under(
        paths.root(),
        &[REVIEWS_DIR],
        &format!("{}.md", report.id),
        report_markdown(report).as_bytes(),
    )
    .map_err(|error| format!("The review's page could not be saved: {error}"))
}

/// The newest saved review of a worktree, if it has had one.
pub fn latest_report(paths: &Paths, worktree: &str) -> Option<ReviewReport> {
    progress::list_reports(paths, Some(worktree)).into_iter().next()
}
