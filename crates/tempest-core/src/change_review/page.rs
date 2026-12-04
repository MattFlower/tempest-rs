//! A review as a page the author reads in the app: Markdown, shown in the
//! Markdown viewer. The same three parts as the command line prints: what
//! must be fixed, what is worth a look, and a count of the rest.

use std::fmt::Write as _;
use std::path::PathBuf;

use super::{Finding, REVIEWS_DIR, ReviewReport, Tier, reviews_dir};
use crate::config::{Paths, write_atomic_private_under};

/// Reviewers' words on one line, with nothing in them read as markup.
fn inline(text: &str) -> String {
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
    let _ = match finding.tier {
        Tier::MustFix => writeln!(page, "Found by {by}, independently.\n"),
        _ => writeln!(page, "Found by {by}. Here because: {}.\n", inline(&finding.why)),
    };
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
        reviewers.join(", "),
    );
    let must: Vec<&Finding> = report.in_tier(Tier::MustFix).collect();
    let look: Vec<&Finding> = report.in_tier(Tier::WorthALook).collect();
    if must.is_empty() && look.is_empty() {
        // One reviewer finding nothing is half a review.
        page.push_str(if report.reviewers.iter().any(|run| run.error.is_some()) {
            "**No findings from the one reviewer that finished.** Review again for a full review.\n\n"
        } else {
            "**No findings.** Nothing here needs fixing before a pull request.\n\n"
        });
    }
    if !must.is_empty() {
        let _ = writeln!(page, "## Must fix ({})\n\nBoth reviewers found these.\n", must.len());
        must.iter().for_each(|found| finding(&mut page, found));
    }
    if !look.is_empty() {
        let _ = writeln!(
            page,
            "## Worth a look ({})\n\nOne reviewer's word. Check each, and fix it only if it is right.\n",
            look.len()
        );
        look.iter().for_each(|found| finding(&mut page, found));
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
    // A report names its worktree by the path git gives, links resolved.
    let same = std::fs::canonicalize(worktree).ok().map(|path| path.to_string_lossy().into_owned());
    std::fs::read_dir(reviews_dir(paths))
        .ok()?
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .filter_map(|entry| {
            serde_json::from_slice::<ReviewReport>(&std::fs::read(entry.path()).ok()?).ok()
        })
        .filter(|report| report.worktree == worktree || same.as_deref() == Some(&report.worktree))
        .max_by_key(|report| report.created_at_ms)
}
