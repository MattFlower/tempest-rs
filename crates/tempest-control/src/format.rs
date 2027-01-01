//! What the `tempest` command line prints when `--json` is not given.

use tempest_core::change_review::{Finding, ReviewReport, Tier, WithheldAs, page};
use tempest_core::issue::one_line;
use tempest_core::schedule::{RunRecord, ScheduleTarget};

use crate::schedule::{
    RemoveScheduleResult, RunScheduleResult, ScheduleMutationResult, ScheduleSummary,
};
use crate::types::{
    AgentInfo, AgentMessagesResult, CreateWorktreeResult, Delivery, FanOutRun, LaunchAgentResult,
    RepoInfo, SendMessageResult, SetWorktreeTitleResult, WaitResult, WaitStatus, WhoamiResult,
    WorktreeInfo,
};

/// Columns padded to their widest cell, with no trailing spaces.
pub fn table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let widths: Vec<usize> = headers
        .iter()
        .enumerate()
        .map(|(column, header)| {
            let cells =
                rows.iter().filter_map(|row| row.get(column)).map(|cell| cell.chars().count());
            cells.chain([header.chars().count()]).max().unwrap_or(0)
        })
        .collect();
    let line = |cells: Vec<&str>| {
        let padded: Vec<String> =
            cells.iter().zip(&widths).map(|(cell, width)| format!("{cell:<width$}")).collect();
        padded.join("  ").trim_end().to_owned()
    };
    let mut lines = vec![line(headers.to_vec())];
    lines.extend(rows.iter().map(|row| line(row.iter().map(String::as_str).collect())));
    lines.join("\n")
}

pub fn repos(repos: &[RepoInfo]) -> String {
    if repos.is_empty() {
        return "No repositories configured.".to_owned();
    }
    let rows: Vec<Vec<String>> = repos
        .iter()
        .map(|repo| {
            vec![repo.name.clone(), repo.vcs_type.clone(), repo.id.clone(), repo.path.clone()]
        })
        .collect();
    table(&["NAME", "VCS", "ID", "PATH"], &rows)
}

pub fn worktrees(worktrees: &[WorktreeInfo]) -> String {
    if worktrees.is_empty() {
        return "No worktrees found.".to_owned();
    }
    let rows: Vec<Vec<String>> = worktrees
        .iter()
        .map(|ws| {
            vec![
                ws.repo_name.clone(),
                ws.name.clone(),
                ws.activity_state.clone(),
                ws.id.clone(),
                ws.path.clone(),
                // Last, being words: the columns before it stay where
                // tempest2 put them for whatever reads them by position.
                ws.title.clone().unwrap_or_default(),
            ]
        })
        .collect();
    table(&["REPO", "WORKTREE", "ACTIVITY", "ID", "PATH", "TITLE"], &rows)
}

pub fn titled_worktree(result: &SetWorktreeTitleResult) -> String {
    let worktree = &result.worktree;
    let name = format!("{}/{}", worktree.repo_name, worktree.name);
    match (&result.note, &worktree.title) {
        (Some(note), _) => note.clone(),
        (None, Some(title)) => format!("Worktree {name} is now titled “{title}”"),
        (None, None) => format!("Worktree {name} has no title now"),
    }
}

fn activity_notes(agent: &LaunchAgentResult, prefix: &str) -> Vec<String> {
    let capabilities = &agent.activity_capabilities;
    capabilities
        .reason
        .iter()
        .chain(capabilities.limitations.iter().flatten())
        .map(|note| format!("{prefix}{note}"))
        .collect()
}

/// A new worktree. That its agent could not be started is not in it: it is an
/// error, [`CreateWorktreeResult::launch_failure`].
pub fn created_worktree(result: &CreateWorktreeResult) -> String {
    let worktree = &result.worktree;
    let mut lines = vec![
        format!("Created worktree {}/{}", one_line(&worktree.repo_name), worktree.name),
        format!("  id:   {}", worktree.id),
    ];
    lines.extend(worktree.title.iter().map(|title| format!("  title: {title}")));
    lines.push(format!("  path: {}", worktree.path));
    if let Some(machine) = &result.machine {
        lines.push(format!("  host: {machine}"));
    }
    if let Some(placement) = &result.placement {
        lines.push(format!("  note: {placement}"));
    }
    if let Some(issue) = &result.issue {
        let (title, url) = (one_line(&issue.title), one_line(&issue.url));
        lines.push(format!("  issue: {} {title} ({url})", issue.label()));
    }
    if let Some(url) = &result.pr_url {
        lines.push(format!("  pr:   {url}"));
    }
    if let Some(summary) = result.worktree_include.as_ref().and_then(|r| r.summary()) {
        lines.push(format!("  .worktreeinclude: {}", sanitize_terminal_text(&summary)));
    }
    if result.prepare_script_skipped {
        lines.push(
            "  note: skipped repository prepare script for pull request checkout; run it manually if you trust this PR."
                .to_owned(),
        );
    }
    if let Some(error) = &result.prepare_script_error {
        lines.push(format!("  warning: {}", sanitize_terminal_lines(error)));
    }
    if let Some(note) = &result.title_note {
        lines.push(format!("  note: {note}"));
    }
    for warning in &result.warnings {
        lines.push(format!("  warning: {}", sanitize_terminal_lines(warning)));
    }
    if let Some(agent) = &result.agent {
        lines.push(format!("Launched {} agent {}", agent.kind, agent.id));
        lines.extend(activity_notes(agent, "  activity note: "));
    }
    lines.join("\n")
}

fn activity_word(label: crate::types::ActivityLabel) -> String {
    serde_json::to_value(label)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

pub fn agents(agents: &[AgentInfo]) -> String {
    if agents.is_empty() {
        return "No agent sessions found.".to_owned();
    }
    let rows: Vec<Vec<String>> = agents
        .iter()
        .map(|agent| {
            vec![
                agent.id.clone(),
                agent.kind.to_string(),
                activity_word(agent.activity_state),
                if agent.running { "yes" } else { "no" }.to_owned(),
                agent.worktree_name.clone().unwrap_or_else(|| agent.worktree_path.clone()),
                agent.label.clone(),
                agent.parent_agent_id.clone().unwrap_or_else(|| "-".to_owned()),
            ]
        })
        .collect();
    table(&["ID", "AGENT", "STATE", "RUNNING", "WORKTREE", "LABEL", "PARENT"], &rows)
}

pub fn launched_agent(agent: &LaunchAgentResult) -> String {
    let worktree = agent.worktree_name.as_deref().unwrap_or(&agent.worktree_path);
    let mut lines = vec![
        format!("Launched {} agent", agent.kind),
        format!("  id:        {}", agent.id),
        format!("  worktree:  {worktree} ({})", agent.worktree_path),
    ];
    if let Some(pid) = agent.pid {
        lines.push(format!("  pid:       {pid}"));
    }
    if let Some(parent) = &agent.parent_agent_id {
        lines.push(format!("  parent:    {parent}"));
    }
    if !agent.notify_on_complete {
        lines.push("  notify:    off (turn completion suppressed)".to_owned());
    }
    lines.extend(activity_notes(agent, "  note:      "));
    lines.join("\n")
}

pub fn sent(result: &SendMessageResult) -> String {
    let target = &result.target_id;
    match result.delivered {
        Delivery::WokeWaiter => format!("Delivered reply directly to waiting agent {target}."),
        Delivery::Held => format!(
            "Held reply briefly for waiting agent {target} (will fall back to queued/PTY delivery if wait does not resume)."
        ),
        Delivery::Queued => format!(
            "Queued message for {target} (queue: {}; will deliver when idle).",
            result.queue_length.unwrap_or(1)
        ),
        Delivery::Immediate | Delivery::Manual => format!("Sent message to {target}."),
    }
}

pub fn waited(result: &WaitResult) -> String {
    let (id, kind) = (&result.id, result.kind);
    let mut lines = Vec::new();
    match (result.status, &result.message) {
        (WaitStatus::Message, Some(message)) => {
            let worktree = message
                .from_worktree_name
                .as_ref()
                .map(|name| format!(" ({name})"))
                .unwrap_or_default();
            lines.push(format!(
                "Message from {} agent {}{worktree}:",
                message.from_kind, message.from_agent_id
            ));
            lines.push(message.text.clone());
        }
        (WaitStatus::Idle, _) => lines.push(format!("Agent {id} ({kind}) is idle.")),
        (WaitStatus::NeedsInput, _) => lines.push(format!("Agent {id} ({kind}) needs input.")),
        (WaitStatus::Exited, _) => {
            let code =
                result.process_exit_code.map(|code| format!(" (exit {code})")).unwrap_or_default();
            lines.push(format!("Agent {id} ({kind}) exited{code}."));
        }
        (WaitStatus::Unsupported, _) => {
            let reason = result
                .reason
                .clone()
                .unwrap_or_else(|| format!("{kind} cannot report the requested state."));
            lines.push(format!("Unsupported: {reason}"));
        }
        _ => lines.push(format!(
            "Timed out waiting for agent {id} ({kind}; state: {}).",
            activity_word(result.activity_state)
        )),
    }
    lines.extend(
        result.limitations.iter().flatten().map(|limitation| format!("Note: {limitation}")),
    );
    lines.join("\n")
}

pub fn whoami(info: &WhoamiResult) -> String {
    let mut lines = vec![format!(
        "agentId:           {}",
        info.agent_id.as_deref().unwrap_or("(not an agent tab)")
    )];
    let mut field = |name: &str, value: Option<String>| {
        if let Some(value) = value {
            lines.push(format!("{:<19}{value}", format!("{name}:")));
        }
    };
    field("kind", info.kind.map(|kind| kind.to_string()));
    field("worktree", info.worktree_name.clone());
    field("worktreePath", info.worktree_path.clone());
    field("parentAgentId", info.parent_agent_id.clone());
    field("lastSenderAgentId", info.last_sender_agent_id.clone());
    field("activityState", info.activity_state.map(activity_word));
    lines.join("\n")
}

pub fn messages(result: &AgentMessagesResult) -> String {
    if result.messages.is_empty() {
        return format!("No inbox messages for {} agent {}.", result.kind, result.id);
    }
    let word = |value: serde_json::Value| value.as_str().unwrap_or_default().to_owned();
    let blocks: Vec<String> = result
        .messages
        .iter()
        .map(|message| {
            let sender = match &message.from_agent_id {
                Some(id) => {
                    let kind = message.from_kind.map(|kind| kind.to_string());
                    let worktree = message
                        .from_worktree_name
                        .as_ref()
                        .map(|name| format!(" ({name})"))
                        .unwrap_or_default();
                    format!("{} {id}{worktree}", kind.as_deref().unwrap_or("agent"))
                }
                None => "external caller".to_owned(),
            };
            format!(
                "[{}] {}/{} from {sender}\n{}",
                message.received_at,
                word(serde_json::to_value(message.status).unwrap_or_default()),
                word(serde_json::to_value(message.delivery_method).unwrap_or_default()),
                message.text
            )
        })
        .collect();
    blocks.join("\n\n---\n\n")
}

pub fn fan_out_run_json(run: &FanOutRun) -> serde_json::Value {
    let mut clean = run.clone();
    clean.redact_secrets();
    let discrepancies = clean.include_discrepancies();
    if discrepancies.is_empty() {
        serde_json::json!({ "ok": true, "run": clean })
    } else {
        serde_json::json!({
            "ok": true,
            "run": clean,
            "includeDiscrepancies": discrepancies,
        })
    }
}

/// Escape C0/C1/DEL control characters (including ANSI ESC, CR, LF, and TAB)
/// before printing untrusted repository filenames or reasons to a terminal.
fn sanitize_terminal_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_control() {
            for esc in ch.escape_default() {
                out.push(esc);
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// [`sanitize_terminal_text`] for what a host or a program said, which can be
/// of several lines: line breaks stay, and so do tabs, which git indents with.
fn sanitize_terminal_lines(text: &str) -> String {
    let line = |line: &str| line.split('\t').map(sanitize_terminal_text).collect::<Vec<_>>();
    text.lines().map(|said| line(said).join("\t")).collect::<Vec<_>>().join("\n")
}

pub fn fan_out_run(run: &FanOutRun) -> String {
    let mut lines = vec![format!(
        "Fan-out run {} ({}) in {} from {} ({})",
        run.name,
        run.id,
        run.repo_name,
        run.base_label,
        run.short_base_commit()
    )];
    let rows: Vec<Vec<String>> = run
        .contestants
        .iter()
        .map(|c| {
            let mut clean = c.clone();
            clean.redact_secrets();
            let status = if let Some(err) = &clean.launch_error {
                format!("launch error: {}", sanitize_terminal_lines(err))
            } else if let Some(err) = &clean.prepare_error {
                format!("running (prepare warning: {})", sanitize_terminal_lines(err))
            } else {
                "launched".to_owned()
            };
            vec![
                clean.display_label(),
                clean.worktree_name,
                clean.branch_name,
                clean.agent_id.unwrap_or_else(|| "-".to_owned()),
                status,
            ]
        })
        .collect();
    lines.push(table(&["CONTESTANT", "WORKTREE", "BRANCH", "AGENT ID", "STATUS"], &rows));
    if run.has_any_include_activity() {
        lines.push(String::new());
        lines.push(".worktreeinclude:".to_owned());
        for (idx, c) in run.contestants.iter().enumerate() {
            let mut parts: Vec<String> = Vec::new();
            match &c.worktree_include {
                Some(report) if !report.is_empty() => {
                    if !report.copied.is_empty() {
                        let shown: Vec<String> = report
                            .copied
                            .iter()
                            .take(10)
                            .map(|p| sanitize_terminal_text(p))
                            .collect();
                        let mut copied_str = shown.join(", ");
                        if report.copied.len() > shown.len() {
                            copied_str.push_str(&format!(
                                ", +{} more",
                                report.copied.len() - shown.len()
                            ));
                        }
                        parts.push(format!("copied {} ({copied_str})", report.copied.len()));
                    } else {
                        parts.push("copied 0".to_owned());
                    }
                    let total_skipped = report.total_skipped();
                    if total_skipped > 0 {
                        let shown: Vec<String> = report
                            .skipped
                            .iter()
                            .take(10)
                            .map(|e| {
                                format!(
                                    "{}: {}",
                                    sanitize_terminal_text(&e.path),
                                    sanitize_terminal_text(&e.reason)
                                )
                            })
                            .collect();
                        let mut skip_str = shown.join("; ");
                        if total_skipped > shown.len() {
                            skip_str.push_str(&format!("; +{} more", total_skipped - shown.len()));
                        }
                        parts.push(format!("skipped {total_skipped} ({skip_str})"));
                    }
                    if let Some(limit) = &report.limit_reached {
                        parts.push(format!("stopped ({})", sanitize_terminal_text(limit)));
                    }
                }
                _ => parts.push("none".to_owned()),
            }
            lines.push(format!(
                "  {} ({}): {}",
                c.display_label(),
                c.worktree_name,
                parts.join("; ")
            ));
            let not_copied = run.uncopied_include_files(idx);
            if !not_copied.is_empty() {
                let items: Vec<String> = not_copied
                    .iter()
                    .map(|item| match &item.reason {
                        Some(reason) => format!(
                            "{} ({})",
                            sanitize_terminal_text(&item.path),
                            sanitize_terminal_text(reason)
                        ),
                        None => sanitize_terminal_text(&item.path),
                    })
                    .collect();
                let all_already_exist = not_copied.iter().all(|item| {
                    item.reason.as_deref()
                        == Some(tempest_core::worktree_include::SKIP_REASON_ALREADY_EXISTS)
                });
                let prefix = if all_already_exist { "Note" } else { "WARNING" };
                lines.push(format!(
                    "    {prefix}: not copied here (copied into other contestants): {}",
                    items.join(", ")
                ));
            }
        }
    }
    lines.join("\n")
}

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

fn review_finding(lines: &mut Vec<String>, finding: &Finding) {
    let place = if finding.line > 0 {
        format!("{}:{}", finding.file, finding.line)
    } else {
        finding.file.clone()
    };
    lines.push(format!(
        "  {} [{}] {place} — {}",
        finding.id,
        finding.severity.as_str(),
        finding.title
    ));
    for line in finding.failure_scenario.lines() {
        lines.push(format!("     {line}"));
    }
    if !finding.rule.is_empty() {
        lines.push(format!("     Rule: {}", finding.rule));
    }
    let by = finding.reviewers.join(" and ");
    lines.push(format!("     {}", page::found_by(finding, &by)));
    if let Some(check) = finding.check.as_ref().filter(|_| finding.tier == Tier::Ask) {
        let quote = page::asked_about(check).0.split_whitespace().collect::<Vec<_>>().join(" ");
        if !quote.is_empty() {
            lines.push(format!("     \"{quote}\""));
        }
        lines.push(format!("     {}", page::written_at(check)));
        if let Some(serious) = page::serious_if_left(check) {
            lines.push(format!("     {serious}"));
        }
    }
}

/// A change review as the author reads it: what to fix, what to ask
/// about first, and a count of the rest. `all` lists the rest too.
pub fn change_review(report: &ReviewReport, all: bool) -> String {
    let short = |sha: &str| sha.chars().take(8).collect::<String>();
    let reviewers: Vec<String> = report
        .reviewers
        .iter()
        .map(|run| match &run.error {
            Some(_) => format!("{} (did not finish)", run.agent),
            None => run.agent.clone(),
        })
        .collect();
    let mut lines = vec![
        format!(
            "Change review {}: {}, +{} -{} against {} ({})",
            report.id,
            plural(report.files_changed, "file", "files"),
            report.additions,
            report.deletions,
            report.base_name,
            short(&report.base)
        ),
        format!("Reviewers: {}", page::reviewers_line(report, &reviewers)),
    ];
    lines.extend(page::stages_text(report));
    lines.extend(page::round_text(report));
    let fix: Vec<&Finding> = report.in_tier(Tier::Fix).collect();
    let ask: Vec<&Finding> = report.in_tier(Tier::Ask).collect();
    if fix.is_empty() && ask.is_empty() {
        lines.push(String::new());
        let (first, rest) = page::empty_text(report);
        lines.push(format!("{first} {rest}"));
    }
    if !fix.is_empty() {
        lines.push(String::new());
        lines.push(format!("Fix ({}): {}", fix.len(), page::FIX));
        fix.iter().for_each(|finding| review_finding(&mut lines, finding));
    }
    if !ask.is_empty() {
        lines.push(String::new());
        lines.push(format!("Ask first ({}): {}", ask.len(), page::ASK));
        ask.iter().for_each(|finding| review_finding(&mut lines, finding));
    }
    let follow_ups: Vec<&Finding> = report.in_tier(Tier::FollowUp).collect();
    if !follow_ups.is_empty() {
        lines.push(String::new());
        lines.push(format!("Follow-ups ({}): {}", follow_ups.len(), page::FOLLOW_UPS));
        for finding in follow_ups {
            // Named and no more: agents read this too, and tend to fix
            // what they are shown.
            let serious = finding.check.as_ref().and_then(page::serious_if_left).is_some();
            // On one line, whatever the reviewer's text holds.
            let one_line = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
            lines.push(format!(
                "  {} {}:{} — {}{}",
                finding.id,
                page::without_line_breaks(&finding.file),
                finding.line,
                one_line(&finding.title),
                if serious { " (serious if left)" } else { "" }
            ));
        }
        lines.push(format!(
            "  `tempest review follow-up {} <id>` shows one in full; add session, ticket, here or discard to choose.",
            report.id
        ));
    }
    let counts = report.withheld_counts();
    if !counts.is_empty() {
        lines.push(String::new());
        // What could not be confirmed is unconfirmed, not unimportant.
        let cut = counts
            .iter()
            .any(|(kind, _)| matches!(kind, WithheldAs::Unconfirmed | WithheldAs::BesideChange));
        if all {
            lines.push(
                "Withheld: minor, pre-existing, not part of this change, not confirmed, or resolved since the last review."
                    .to_owned(),
            );
            report.in_tier(Tier::Withheld).for_each(|finding| review_finding(&mut lines, finding));
        } else {
            let counts: Vec<String> =
                counts.iter().map(|(kind, count)| format!("{count} {}", kind.label())).collect();
            lines.push(format!(
                "Not shown: {}. {}`tempest review show {} --all` lists them.",
                counts.join(", "),
                if cut { "" } else { "Nothing there needs doing; " },
                report.id
            ));
        }
    }
    if !report.notes.is_empty() {
        lines.push(String::new());
        lines.extend(report.notes.iter().map(|note| format!("Note: {note}")));
    }
    lines.join("\n")
}

pub fn fan_out_runs(runs: &[FanOutRun]) -> String {
    if runs.is_empty() {
        return "No fan-out runs recorded.".to_owned();
    }
    let rows: Vec<Vec<String>> = runs
        .iter()
        .map(|run| {
            vec![
                run.id.clone(),
                run.name.clone(),
                run.repo_name.clone(),
                format!("{} ({})", run.base_label, run.short_base_commit()),
                run.contestants.len().to_string(),
            ]
        })
        .collect();
    table(&["ID", "NAME", "REPO", "BASE", "CONTESTANTS"], &rows)
}

pub fn schedules(items: &[ScheduleSummary]) -> String {
    if items.is_empty() {
        return "No schedules configured.".to_owned();
    }
    let rows: Vec<Vec<String>> = items
        .iter()
        .map(|item| {
            let s = &item.schedule;
            let state = if s.enabled { "enabled" } else { "paused" }.to_owned();
            let target = match &s.target {
                ScheduleTarget::ExistingWorktree { worktree_path } => worktree_path
                    .rsplit('/')
                    .find(|part| !part.is_empty())
                    .unwrap_or(worktree_path)
                    .to_owned(),
                ScheduleTarget::NewWorktree { name_pattern, .. } => {
                    format!("new:{name_pattern}")
                }
            };
            let last = match &item.last_run {
                Some(run) => format!("{} ({})", run.outcome.label(), run.trigger.label()),
                None => "-".to_owned(),
            };
            let next = item.next_run_at.clone().unwrap_or_else(|| "-".to_owned());
            vec![
                s.id.clone(),
                s.name.clone(),
                state,
                s.agent.to_string(),
                item.cadence_label.clone(),
                target,
                next,
                last,
            ]
        })
        .collect();
    table(&["ID", "NAME", "STATE", "AGENT", "WHEN", "TARGET", "NEXT RUN", "LAST RUN"], &rows)
}

pub fn schedule_mutation(verb: &str, result: &ScheduleMutationResult) -> String {
    let s = &result.schedule;
    let state = if s.enabled { "enabled" } else { "paused" };
    let mut lines = vec![
        format!("{verb} schedule '{}' ({})", s.name, s.id),
        format!("  state:      {state}"),
        format!("  agent:      {} (permissions: {})", s.agent, s.permission_mode.as_str()),
        format!("  when:       {}", s.cadence.describe()),
        format!("  launchd:    {}", result.launchd_label),
    ];
    if let Some(next) = &result.next_run_at {
        lines.push(format!("  next run:   {next}"));
    }
    if let Some(warning) = &result.permission_warning {
        lines.push(format!("  warning:    {warning}"));
    }
    lines.join("\n")
}

pub fn schedule_removed(result: &RemoveScheduleResult) -> String {
    format!(
        "Removed schedule '{}' ({}) and unloaded {}.",
        result.name, result.id, result.launchd_label
    )
}

pub fn schedule_run(result: &RunScheduleResult) -> String {
    let mut r = result.record.clone();
    r.redact_secrets();
    let mut lines = vec![format!(
        "Schedule '{}' ({}) — {} [{}]",
        sanitize_terminal_text(&r.schedule_name),
        sanitize_terminal_text(&r.schedule_id),
        r.outcome.label(),
        r.trigger.label()
    )];
    if let Some(wt) = &r.worktree_path {
        lines.push(format!("  worktree: {}", sanitize_terminal_text(wt)));
    }
    if let Some(agent_id) = &r.agent_id {
        lines.push(format!("  agent:    {}", sanitize_terminal_text(agent_id)));
    }
    if let Some(warning) = &r.warning {
        lines.push(format!("  warning:  {}", sanitize_terminal_lines(warning)));
    }
    if let Some(error) = &r.error {
        lines.push(format!("  detail:   {}", sanitize_terminal_lines(error)));
    }
    lines.join("\n")
}

pub fn schedule_history(records: &[RunRecord]) -> String {
    if records.is_empty() {
        return "No scheduled run history yet.".to_owned();
    }
    let rows: Vec<Vec<String>> = records
        .iter()
        .map(|record| {
            let mut r = record.clone();
            r.redact_secrets();
            let detail = r.error.as_deref().or(r.warning.as_deref()).unwrap_or("-");
            vec![
                sanitize_terminal_text(&r.started_at),
                sanitize_terminal_text(&r.schedule_name),
                r.trigger.label().to_owned(),
                r.outcome.label().to_owned(),
                r.agent_id.as_deref().map(sanitize_terminal_text).unwrap_or_else(|| "-".to_owned()),
                r.worktree_path
                    .as_deref()
                    .map(sanitize_terminal_text)
                    .unwrap_or_else(|| "-".to_owned()),
                sanitize_terminal_lines(detail),
            ]
        })
        .collect();
    table(&["TIME", "SCHEDULE", "TRIGGER", "OUTCOME", "AGENT", "WORKTREE", "DETAIL"], &rows)
}

pub fn browser_tabs(resp: &tempest_core::browser::protocol::TabsResponse) -> String {
    if resp.tabs.is_empty() {
        return format!("No browser tabs open in {}.", resp.worktree_path);
    }
    let rows: Vec<Vec<String>> = resp
        .tabs
        .iter()
        .map(|tab| {
            let state = match tab.control_state {
                tempest_core::browser::control::ControlStateKind::UserOwned => "user_owned",
                tempest_core::browser::control::ControlStateKind::AgentDriving => "agent_driving",
                tempest_core::browser::control::ControlStateKind::UserDriving => "user_driving",
                tempest_core::browser::control::ControlStateKind::Revoked => "revoked",
            };
            vec![
                tab.tab_id.clone(),
                state.to_owned(),
                if tab.visible { "yes".into() } else { "no".into() },
                tempest_core::browser::snapshot::sanitize_untrusted_inline(&tab.url, 120),
                tempest_core::browser::snapshot::sanitize_untrusted_inline(&tab.title, 80),
            ]
        })
        .collect();
    table(&["TAB ID", "STATE", "VISIBLE", "URL", "TITLE (untrusted)"], &rows)
}

pub fn browser_forwards(resp: &tempest_core::browser::protocol::ForwardsResponse) -> String {
    if resp.forwards.is_empty() {
        return format!("No active port forwards for {}.", resp.worktree_path);
    }
    let rows: Vec<Vec<String>> = resp
        .forwards
        .iter()
        .map(|fwd| {
            let local = if fwd.remapped {
                format!("{} (remapped)", fwd.local_url)
            } else {
                fwd.local_url.clone()
            };
            vec![
                fwd.host.clone(),
                fwd.remote_port.to_string(),
                local,
                fwd.state.clone(),
                fwd.tab_count.to_string(),
                fwd.error.clone().unwrap_or_default(),
            ]
        })
        .collect();
    table(&["HOST", "HOST PORT", "LOCAL ADDRESS", "STATE", "TABS", "ERROR"], &rows)
}

#[cfg(test)]
mod tests {
    use tempest_core::worktree_include::{SkippedEntry, WorktreeIncludeReport};

    use super::*;
    use crate::types::{
        ActivityCapabilities, ActivityLabel, AgentKind, ExitCode, InboxMessage, InboxStatus,
        IncomingMessage,
    };

    fn launched() -> LaunchAgentResult {
        LaunchAgentResult {
            id: "a1".into(),
            kind: AgentKind::Antigravity,
            label: "Antigravity".into(),
            worktree_path: "/ws/api".into(),
            worktree_id: Some("w1".into()),
            worktree_name: Some("api".into()),
            pid: Some(42),
            parent_agent_id: Some("p1".into()),
            activity_capabilities: ActivityCapabilities::of(
                AgentKind::Antigravity,
                Some(true),
                None,
            ),
            header_attached: true,
            notify_on_complete: true,
            omlx: false,
        }
    }

    fn wait(status: WaitStatus) -> WaitResult {
        WaitResult {
            id: "a1".into(),
            kind: AgentKind::Codex,
            status,
            exit_code: status.exit_code(),
            activity_state: ActivityLabel::Working,
            activity_capabilities: ActivityCapabilities::default(),
            process_exit_code: None,
            message: None,
            reason: None,
            limitations: None,
        }
    }

    #[test]
    fn what_a_scheduled_runs_script_said_cannot_act_on_the_terminal() {
        let record: RunRecord = serde_json::from_value(serde_json::json!({
            "id": "r1", "scheduleId": "s1", "scheduleName": "Nightly", "startedAt": "now",
            "trigger": "manual", "outcome": "launched", "warning": "exit 1:\nno\u{1b}]0;x",
            "agentId": "a1",
        }))
        .unwrap();
        let history = schedule_history(&[record.clone(), record.clone()]);
        assert_eq!(history.matches("exit 1:\nno\\u{1b}]0;x").count(), 2, "{history}");
        let failed = RunRecord { error: record.warning.clone(), ..record };
        let run = RunScheduleResult { record: failed, agent: None, prepare_script_error: None };
        let shown = schedule_run(&run);
        assert!(shown.contains("  warning:  exit 1:\nno\\u{1b}]0;x\n"), "{shown}");
        assert!(shown.ends_with("  detail:   exit 1:\nno\\u{1b}]0;x"), "{shown}");
    }

    #[test]
    fn tables_pad_columns_and_trim_line_ends() {
        let rows = vec![vec!["api".to_owned(), "git".to_owned(), "".to_owned()]];
        assert_eq!(table(&["NAME", "VCS", "ID"], &rows), "NAME  VCS  ID\napi   git");
        assert_eq!(repos(&[]), "No repositories configured.");
        assert_eq!(worktrees(&[]), "No worktrees found.");
        assert_eq!(agents(&[]), "No agent sessions found.");
    }

    #[test]
    fn a_launch_lists_what_cannot_be_observed() {
        assert_eq!(
            launched_agent(&launched()),
            "Launched antigravity agent\n  id:        a1\n  worktree:  api (/ws/api)\n  pid:       42\n  parent:    p1\n  note:      Antigravity (agy) has no permission-prompt hook; pending approvals appear as working"
        );
    }

    #[test]
    fn a_created_worktree() {
        let worktree = WorktreeInfo {
            id: "w1".into(),
            name: "fix".into(),
            path: "/ws/fix".into(),
            repo_id: "r1".into(),
            repo_name: "api".into(),
            repo_path: "/code/api".into(),
            title: None,
            activity_state: "none".into(),
            status: "idle".into(),
        };
        let result = CreateWorktreeResult {
            worktree,
            worktree_include: None,
            prepare_script_error: Some("prepare failed".into()),
            prepare_script_skipped: false,
            warnings: Vec::new(),
            issue: None,
            pr_url: None,
            title_note: None,
            agent: None,
            launch_error: None,
            agent_may_be_running: false,
            machine: None,
            placement: None,
        };
        assert_eq!(
            created_worktree(&result),
            "Created worktree api/fix\n  id:   w1\n  path: /ws/fix\n  warning: prepare failed"
        );
        let issue = tempest_core::issue::LinkedIssue {
            source: tempest_core::issue::IssueSource::Linear,
            number: 7,
            title: "Fix \x1b[31mlogin\n  host: staging".into(),
            url: "https://example.test/OPS-7\n".into(),
            repo_slug: None,
            identifier: Some("OPS-7".into()),
        };
        let linked =
            CreateWorktreeResult { issue: Some(issue), prepare_script_error: None, ..result };
        assert_eq!(
            created_worktree(&linked),
            "Created worktree api/fix\n  id:   w1\n  path: /ws/fix\n  issue: OPS-7 Fix login   \
             host: staging (https://example.test/OPS-7)"
        );
        // A tab in the repository's folder name does not split the line.
        let mut tabbed = linked.clone();
        tabbed.worktree.repo_name = "my\tapi".into();
        assert!(created_worktree(&tabbed).starts_with("Created worktree my api/fix\n"));
        // That no agent could be started is an error of its own.
        let alone = CreateWorktreeResult {
            issue: None,
            launch_error: Some("box is out of reach.".into()),
            ..linked
        };
        assert_eq!(
            created_worktree(&alone),
            "Created worktree api/fix\n  id:   w1\n  path: /ws/fix"
        );
        assert_eq!(
            alone.launch_failure().unwrap().message,
            "The worktree was created at /ws/fix, but the agent could not be started in it. Do \
             not create it again: launch an agent in that worktree instead. The agent's error: \
             box is out of reach."
        );
        let mut hostile = alone.clone();
        hostile.worktree.path = "/ws\x1b]0;x/fix".into();
        let message = hostile.launch_failure().unwrap().message;
        assert!(message.starts_with("The worktree was created at /ws\\u{1b}]0;x/fix, but"));
        // It may be running: nobody is told to start another.
        let unsure = CreateWorktreeResult { agent_may_be_running: true, ..alone };
        let answer = unsure.to_json();
        assert_eq!(answer["agentMayBeRunning"], true);
        assert_eq!(
            answer["error"],
            "The worktree was created at /ws/fix, but it is not known whether the agent started \
             in it. Do not create it again. The agent's error: box is out of reach."
        );
        // A name in the repository cannot act on the terminal.
        let include = WorktreeIncludeReport {
            skipped: vec![SkippedEntry {
                path: "../\x1b[32mup\n".into(),
                reason: "'..' pattern refused".into(),
            }],
            ..Default::default()
        };
        let skipped = CreateWorktreeResult { worktree_include: Some(include), ..unsure.clone() };
        assert!(
            created_worktree(&skipped)
                .ends_with("skipped 1 (../\\u{1b}[32mup\\n: '..' pattern refused)"),
            "{}",
            created_worktree(&skipped)
        );
        // What a host said keeps its lines, and cannot write over the warning.
        let told = CreateWorktreeResult {
            launch_error: None,
            prepare_script_error: Some("Prepare script failed (exit 1):\nno\x1b[2K\rfine".into()),
            warnings: vec!["Fetching failed:\r\n\tnotes.txt\nfatal: \u{9b}2J403\x07\n".into()],
            ..unsure
        };
        assert_eq!(
            created_worktree(&told),
            "Created worktree api/fix\n  id:   w1\n  path: /ws/fix\n  \
             warning: Prepare script failed (exit 1):\nno\\u{1b}[2K\\rfine\n  \
             warning: Fetching failed:\n\tnotes.txt\nfatal: \\u{9b}2J403\\u{7}"
        );
        let quiet = LaunchAgentResult { notify_on_complete: false, ..launched() };
        assert!(launched_agent(&quiet).contains("  notify:    off (turn completion suppressed)"));
        assert!(!launched_agent(&launched()).contains("notify:"));
    }

    #[test]
    fn wait_results() {
        assert_eq!(waited(&wait(WaitStatus::Idle)), "Agent a1 (codex) is idle.");
        assert_eq!(waited(&wait(WaitStatus::NeedsInput)), "Agent a1 (codex) needs input.");
        let exited = WaitResult { process_exit_code: Some(1), ..wait(WaitStatus::Exited) };
        assert_eq!(waited(&exited), "Agent a1 (codex) exited (exit 1).");
        assert_eq!(
            waited(&wait(WaitStatus::Unsupported)),
            "Unsupported: codex cannot report the requested state."
        );
        assert_eq!(
            waited(&wait(WaitStatus::Timeout)),
            "Timed out waiting for agent a1 (codex; state: working)."
        );
        let message = IncomingMessage {
            from_agent_id: "b2".into(),
            from_kind: AgentKind::Claude,
            from_worktree_name: Some("api".into()),
            text: "Which branch?".into(),
            received_at: "2026-01-01T00:00:00Z".into(),
        };
        let asked = WaitResult {
            message: Some(message),
            limitations: Some(vec!["a caveat".into()]),
            ..wait(WaitStatus::Message)
        };
        assert_eq!(
            waited(&asked),
            "Message from claude agent b2 (api):\nWhich branch?\nNote: a caveat"
        );
        assert_eq!(asked.exit_code, ExitCode::Message);
    }

    #[test]
    fn send_results_and_whoami() {
        let result = |delivered| SendMessageResult {
            target_id: "a1".into(),
            delivered,
            queue_length: Some(2),
            header_attached: true,
            reason: None,
        };
        assert_eq!(sent(&result(Delivery::Immediate)), "Sent message to a1.");
        assert_eq!(
            sent(&result(Delivery::Queued)),
            "Queued message for a1 (queue: 2; will deliver when idle)."
        );
        assert_eq!(
            sent(&result(Delivery::WokeWaiter)),
            "Delivered reply directly to waiting agent a1."
        );

        assert_eq!(whoami(&WhoamiResult::default()), "agentId:           (not an agent tab)");
        let me = WhoamiResult {
            agent_id: Some("a1".into()),
            kind: Some(AgentKind::Pi),
            worktree_name: Some("api".into()),
            last_sender_agent_id: Some("b2".into()),
            activity_state: Some(ActivityLabel::NeedsInput),
            ..Default::default()
        };
        assert_eq!(
            whoami(&me),
            "agentId:           a1\nkind:              pi\nworktree:          api\nlastSenderAgentId: b2\nactivityState:     needs_input"
        );
    }

    #[test]
    fn inbox_listing() {
        let message = |from: Option<&str>, text: &str| InboxMessage {
            id: "m".into(),
            from_agent_id: from.map(str::to_owned),
            from_kind: from.map(|_| AgentKind::Codex),
            from_worktree_name: None,
            text: text.into(),
            received_at: "T1".into(),
            status: InboxStatus::Delivered,
            delivery_method: Delivery::Immediate,
            delivered_at: None,
        };
        let mut result = AgentMessagesResult {
            id: "a1".into(),
            kind: AgentKind::Claude,
            running: true,
            queued_message_count: 0,
            user_typing: false,
            messages: vec![],
        };
        assert_eq!(messages(&result), "No inbox messages for claude agent a1.");
        result.messages = vec![message(Some("b2"), "done"), message(None, "hello")];
        assert_eq!(
            messages(&result),
            "[T1] delivered/immediate from codex b2\ndone\n\n---\n\n[T1] delivered/immediate from external caller\nhello"
        );
    }

    #[test]
    fn fan_out_run_text_and_json_show_worktreeinclude_and_call_out_missing_files() {
        use tempest_core::fan_out::FanOutContestant;
        use tempest_core::worktree_include::{SkippedEntry, WorktreeIncludeReport};

        let run = FanOutRun {
            id: "run-inc".into(),
            name: "demo".into(),
            repo_id: "r1".into(),
            repo_path: "/tmp/repo".into(),
            repo_name: "repo".into(),
            prompt: "test".into(),
            base_label: "main".into(),
            base_commit: "1234567890ab".into(),
            created_at_ms: 1_700_000_000_000,
            kept_worktree_path: None,
            contestants: vec![
                FanOutContestant {
                    host_repo: None,
                    id: "c1".into(),
                    agent: AgentKind::Claude,
                    model: None,
                    effort: None,
                    worktree_id: "w1".into(),
                    worktree_name: "demo-claude".into(),
                    worktree_path: "/tmp/w1".into(),
                    branch_name: "demo-claude".into(),
                    worktree_identity: None,
                    agent_id: Some("a1".into()),
                    prepare_error: None,
                    launch_error: None,
                    worktree_include: Some(WorktreeIncludeReport {
                        copied: vec![".env".into(), ".env.local".into()],
                        skipped: vec![SkippedEntry {
                            path: "../escape.txt".into(),
                            reason: "path escapes repository".into(),
                        }],
                        skipped_overflow: 0,
                        limit_reached: None,
                    }),
                },
                FanOutContestant {
                    host_repo: None,
                    id: "c2".into(),
                    agent: AgentKind::Codex,
                    model: None,
                    effort: None,
                    worktree_id: "w2".into(),
                    worktree_name: "demo-codex".into(),
                    worktree_path: "/tmp/w2".into(),
                    branch_name: "demo-codex".into(),
                    worktree_identity: None,
                    agent_id: Some("a2".into()),
                    prepare_error: None,
                    launch_error: None,
                    worktree_include: Some(WorktreeIncludeReport {
                        copied: vec![".env".into()],
                        skipped: vec![SkippedEntry {
                            path: ".env.local".into(),
                            reason: "not ignored in destination".into(),
                        }],
                        skipped_overflow: 0,
                        limit_reached: None,
                    }),
                },
            ],
        };

        let text = fan_out_run(&run);
        assert!(text.contains(".worktreeinclude:"), "text={text}");
        assert!(text.contains("copied 2 (.env, .env.local)"), "text={text}");
        assert!(text.contains("../escape.txt: path escapes repository"), "text={text}");
        assert!(text.contains(".env.local: not ignored in destination"), "text={text}");
        assert!(
            text.contains(
                "WARNING: not copied here (copied into other contestants): .env.local (not ignored in destination)"
            ),
            "text={text}"
        );

        let json_val = fan_out_run_json(&run);
        assert_eq!(json_val["ok"], true);
        assert_eq!(json_val["run"]["contestants"][0]["worktreeInclude"]["copied"][0], ".env");
        assert_eq!(json_val["includeDiscrepancies"][0]["contestantId"], "c2");
        assert_eq!(json_val["includeDiscrepancies"][0]["notCopied"][0]["path"], ".env.local");
        assert_eq!(
            json_val["includeDiscrepancies"][0]["notCopied"][0]["reason"],
            "not ignored in destination"
        );

        // Existing destination files use a neutral `Note:` with the reason rather
        // than falsely claiming the file is missing, and control characters / ANSI
        // escapes in filenames are neutralized in terminal output (while raw in JSON).
        let mut tricky = run.clone();
        tricky.contestants[0].worktree_include = Some(WorktreeIncludeReport {
            copied: vec!["bad\n\x1b[31mfile\u{9b}2J".into()],
            skipped: Vec::new(),
            skipped_overflow: 0,
            limit_reached: None,
        });
        tricky.contestants[1].worktree_include = Some(WorktreeIncludeReport {
            copied: Vec::new(),
            skipped: vec![SkippedEntry {
                path: "bad\n\x1b[31mfile\u{9b}2J".into(),
                reason: tempest_core::worktree_include::SKIP_REASON_ALREADY_EXISTS.into(),
            }],
            skipped_overflow: 0,
            limit_reached: None,
        });
        tricky.contestants[0].prepare_error = Some("exit 1:\nno\x1b[2K\rfine".into());
        tricky.contestants[1].launch_error = Some("box:\n\u{9b}2Jgone".into());
        let safe_text = fan_out_run(&tricky);
        assert!(
            safe_text.contains("running (prepare warning: exit 1:\nno\\u{1b}[2K\\rfine)\n"),
            "{safe_text:?}"
        );
        assert!(safe_text.contains("launch error: box:\n\\u{9b}2Jgone\n"), "{safe_text:?}");
        assert!(
            !safe_text.contains('\x1b') && !safe_text.contains('\u{9b}'),
            "raw ANSI/C1 escape sequences must be neutralized in CLI text: {safe_text:?}"
        );
        assert!(
            safe_text.contains("Note: not copied here (copied into other contestants): "),
            "existing destination should not be labelled missing: {safe_text}"
        );
        assert!(
            safe_text.contains(&format!(
                "({})",
                tempest_core::worktree_include::SKIP_REASON_ALREADY_EXISTS
            )),
            "safe_text={safe_text}"
        );
        let tricky_json = fan_out_run_json(&tricky);
        assert_eq!(
            tricky_json["includeDiscrepancies"][0]["notCopied"][0]["path"],
            "bad\n\x1b[31mfile\u{9b}2J"
        );

        // Secrets in contestant prepare/launch errors are redacted in both text and JSON.
        let mut leaky = run;
        leaky.contestants[0].prepare_error =
            Some("Prepare failed:\nhttps://build:demo-pass@forge.test/app.git".into());
        leaky.contestants[1].launch_error =
            Some("https://example.com/file?access_token=demo123".into());
        let leaky_text = fan_out_run(&leaky);
        assert!(
            !leaky_text.contains("demo-pass") && !leaky_text.contains("demo123"),
            "{leaky_text}"
        );
        assert!(leaky_text.contains("https://…@forge.test/app.git"), "{leaky_text}");
        assert!(leaky_text.contains("https://example.com/file?…"), "{leaky_text}");
        let leaky_json = fan_out_run_json(&leaky);
        let serialized = leaky_json.to_string();
        assert!(
            !serialized.contains("demo-pass") && !serialized.contains("demo123"),
            "{serialized}"
        );
        assert_eq!(
            leaky_json["run"]["contestants"][0]["prepareError"],
            "Prepare failed:\nhttps://…@forge.test/app.git"
        );
        assert_eq!(
            leaky_json["run"]["contestants"][1]["launchError"],
            "https://example.com/file?…"
        );

        // Cross-field bare repetition: secret labeled in prepareError is masked in launchError.
        leaky.contestants[0].prepare_error = Some("PASSWORD=demo-pass-42".into());
        leaky.contestants[0].launch_error = Some("authentication rejected for demo-pass-42".into());
        let cross_text = fan_out_run(&leaky);
        assert!(!cross_text.contains("demo-pass-42"), "{cross_text}");
        assert!(cross_text.contains("launch error: authentication rejected for …"), "{cross_text}");
        let cross_json = fan_out_run_json(&leaky).to_string();
        assert!(!cross_json.contains("demo-pass-42"), "{cross_json}");
    }

    #[test]
    fn schedule_history_and_run_text_redact_secrets() {
        let record: RunRecord = serde_json::from_value(serde_json::json!({
            "id": "r1",
            "scheduleId": "s1",
            "scheduleName": "Nightly",
            "startedAt": "2026-12-03T09:00:00.000Z",
            "trigger": "scheduled",
            "outcome": "launched",
            "worktreePath": "/tmp/https:/alice:path-pass@forge.test/repo",
            "warning": "Prepare failed: https://build:demo-pass@forge.test/app.git",
            "error": "Fetch failed: https://example.com/file?access_token=demo123",
            "agentId": "a1",
        }))
        .unwrap();
        let history = schedule_history(std::slice::from_ref(&record));
        assert!(
            !history.contains("demo-pass")
                && !history.contains("demo123")
                && !history.contains("path-pass"),
            "{history}"
        );
        assert!(history.contains("/tmp/https:/…@forge.test/repo"), "{history}");
        assert!(history.contains("https://example.com/file?…"), "{history}");
        let run = RunScheduleResult { record, agent: None, prepare_script_error: None };
        let shown = schedule_run(&run);
        assert!(
            !shown.contains("demo-pass")
                && !shown.contains("demo123")
                && !shown.contains("path-pass"),
            "{shown}"
        );
        assert!(shown.contains("  worktree: /tmp/https:/…@forge.test/repo"), "{shown}");
        assert!(shown.contains("https://…@forge.test/app.git"), "{shown}");
        assert!(shown.contains("https://example.com/file?…"), "{shown}");

        // F22/F33: Schedule name credentials and embedded newlines in timestamps/paths are redacted and escaped.
        let forged: RunRecord = serde_json::from_value(serde_json::json!({
            "id": "r2",
            "scheduleId": "s2",
            "scheduleName": "Nightly PASSWORD=demo-pass-42",
            "startedAt": "09:00\nFORGED",
            "trigger": "manual",
            "outcome": "launched",
            "worktreePath": "/tmp/repo\n  agent: forged",
            "agentId": "a2",
        }))
        .unwrap();
        let forged_history = schedule_history(std::slice::from_ref(&forged));
        assert!(!forged_history.contains("demo-pass-42"), "{forged_history}");
        assert!(forged_history.contains("Nightly PASSWORD=…"), "{forged_history}");
        assert!(!forged_history.lines().any(|l| l.trim_start().starts_with("FORGED")));
        assert!(!forged_history.lines().any(|l| l.trim_start().starts_with("agent: forged")));
        let forged_run = schedule_run(&RunScheduleResult {
            record: forged,
            agent: None,
            prepare_script_error: None,
        });
        assert!(!forged_run.contains("demo-pass-42"), "{forged_run}");
        assert!(forged_run.contains("Nightly PASSWORD=…"), "{forged_run}");
        assert!(!forged_run.lines().any(|l| l.trim_start().starts_with("agent: forged")));
    }
}
