//! Running a `tempest` command: parse, carry out, print, and say how the
//! process should exit. Output and exit codes match Tempest 2.

use std::io::{Read, Write};
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};
use tempest_core::change_review::{self, ReviewReport, ReviewRequest, Tier};
use tempest_core::config::{AppConfig, PathResolver, Paths};
use tempest_core::pr::understanding::{AgentContext, ProcessRunner};
use tempest_core::schedule::default_scheduler;
use tempest_hc::labels;

use crate::args::{self, Command, Launch};
use crate::browser::{
    BrowserClient, console_to_safe_json, eval_to_safe_json, format_console_quoted,
    format_eval_quoted, format_snapshot_quoted, quote_page_title, screenshot_metadata_json,
    snapshot_to_safe_json,
};
use crate::format;
use crate::manual::{HELP_TEXT, SKILL_MANUAL};
use crate::old_names;
use crate::schedule::{
    self, AddScheduleParams, EditScheduleParams, RunScheduleOptions, ScheduleEnv,
    SystemFailureNotifier, TargetSpec,
};
use crate::service::Control;
use crate::time::iso8601;
use crate::types::{
    ControlError, CreateWorktreeParams, ExitCode, FanOutParams, LaunchAgentParams,
    SendMessageParams,
};
use tempest_core::browser::snapshot::UNTRUSTED_CONTENT_NOTICE;

/// Where a command reads and writes.
pub struct Io<'a> {
    pub out: &'a mut dyn Write,
    pub err: &'a mut dyn Write,
    pub stdin: &'a mut dyn Read,
}

impl Io<'_> {
    fn line(&mut self, text: &str) {
        if !text.is_empty() {
            let _ = writeln!(self.out, "{}", text.strip_suffix('\n').unwrap_or(text));
        }
    }

    fn json(&mut self, value: &impl Serialize) {
        let text = serde_json::to_value(value)
            .and_then(|value| serde_json::to_string_pretty(&old_names::add(value)))
            .unwrap_or_else(|_| "null".to_owned());
        let _ = writeln!(self.out, "{text}");
    }

    /// Print a result as JSON or as text.
    fn show(&mut self, json: bool, value: &impl Serialize, text: String) {
        if json { self.json(value) } else { self.line(&text) }
    }

    /// All of standard input, without its final newline.
    fn read_all(&mut self) -> String {
        let mut text = String::new();
        let _ = self.stdin.read_to_string(&mut text);
        let text = text.strip_suffix('\n').unwrap_or(&text);
        text.strip_suffix('\r').unwrap_or(text).to_owned()
    }
}

fn read_prompt_source(
    prompt: &Option<String>,
    prompt_file: Option<&str>,
    io: &mut Io,
) -> Result<Option<String>, ControlError> {
    match (prompt, prompt_file) {
        (Some(prompt), _) => Ok(Some(prompt.clone())),
        (None, None) => Ok(None),
        (None, Some("-")) => Ok(Some(io.read_all())),
        (None, Some(file)) => match std::fs::read_to_string(file) {
            Ok(text) => {
                let text = text.strip_suffix('\n').unwrap_or(&text);
                Ok(Some(text.strip_suffix('\r').unwrap_or(text).to_owned()))
            }
            Err(error) => Err(ControlError::bad_request(format!(
                "Could not read prompt file {file}: {error}"
            ))),
        },
    }
}

/// The prompt for a launch: given outright, or read from a file or
/// standard input.
fn prompt_of(launch: &Launch, io: &mut Io) -> Result<Option<String>, ControlError> {
    read_prompt_source(&launch.prompt, launch.prompt_file.as_deref(), io)
}

fn launch_params(
    launch: &Launch,
    worktree: Option<String>,
    io: &mut Io,
) -> Result<LaunchAgentParams, ControlError> {
    Ok(LaunchAgentParams {
        agent: launch.agent,
        prompt: prompt_of(launch, io)?,
        worktree,
        cwd_fallback: None,
        model: launch.model.clone(),
        effort: launch.effort.clone(),
        plan_mode: launch.plan_mode,
        permission_mode: None,
        label: launch.label.clone(),
        focus: launch.focus,
        from_agent_id: launch.from.clone(),
        no_header: launch.no_header,
        schedule_id: None,
        schedule_run_id: None,
    })
}

/// Print a change review. What it withheld is counted, and listed only
/// when asked for: an agent shown a minor finding tends to act on it.
fn show_review(io: &mut Io, json: bool, report: &ReviewReport, all: bool) {
    let mut shown = report.clone();
    if !all {
        shown.findings.retain(|finding| finding.tier != Tier::Withheld);
    }
    let withheld: serde_json::Map<String, Value> = report
        .withheld_counts()
        .into_iter()
        .map(|(kind, count)| (kind.label().to_owned(), json!(count)))
        .collect();
    let value = json!({
        "ok": true,
        "review": shown,
        "mustFix": report.in_tier(Tier::MustFix).count(),
        "worthALook": report.in_tier(Tier::WorthALook).count(),
        "withheld": withheld,
    });
    // Reviewers' words reach a terminal here: no escape sequences.
    let text = tempest_core::browser::snapshot::strip_terminal_escapes(&format::change_review(
        report, all,
    ));
    io.show(json, &value, text);
}

fn execute(
    command: Command,
    json: bool,
    io: &mut Io,
    schedule_env: &ScheduleEnv<'_>,
    connect: &mut dyn FnMut() -> Result<Control, ControlError>,
    browser: &BrowserClient,
) -> Result<ExitCode, ControlError> {
    match command {
        Command::Help => io.line(HELP_TEXT),
        Command::Skill => {
            io.show(json, &json!({ "ok": true, "manual": SKILL_MANUAL }), SKILL_MANUAL.to_owned())
        }
        Command::RepoList => {
            let repos = connect()?.repos_checked()?;
            io.show(json, &json!({ "repos": repos }), format::repos(&repos));
        }
        Command::WorktreeList { repo } => {
            let worktrees = connect()?.worktrees(repo.as_deref())?;
            io.show(json, &json!({ "worktrees": worktrees }), format::worktrees(&worktrees));
        }
        Command::WorktreeTitle { title, worktree } => {
            let set = connect()?.set_worktree_title(worktree.as_deref(), title.as_deref())?;
            io.show(json, &set, format::titled_worktree(&set));
        }
        Command::WorktreeCreate {
            name,
            title,
            repo,
            branch,
            use_existing_branch,
            from_pr,
            from_issue,
            launch,
        } => {
            let agent = match &launch {
                Some(launch) => Some(launch_params(launch, None, io)?),
                None => None,
            };
            let agent = agent.unwrap_or_default();
            let created = connect()?.create_worktree(CreateWorktreeParams {
                name,
                title,
                repo,
                caller_worktree: None,
                cwd_fallback: None,
                branch,
                use_existing_branch,
                from_pr,
                from_issue,
                agent: agent.agent,
                prompt: agent.prompt,
                model: agent.model,
                effort: agent.effort,
                plan_mode: agent.plan_mode,
                label: agent.label,
                focus: agent.focus,
                from_agent_id: agent.from_agent_id,
                no_header: agent.no_header,
            })?;
            io.show(json, &created, format::created_worktree(&created));
        }
        Command::AgentLaunch { worktree, launch } => {
            let params = launch_params(&launch, worktree, io)?;
            let agent = connect()?.launch(params)?;
            io.show(json, &json!({ "agent": agent }), format::launched_agent(&agent));
        }
        Command::AgentList { worktree, all } => {
            let agents = connect()?.agents(worktree.as_deref(), all)?;
            io.show(json, &json!({ "agents": agents }), format::agents(&agents));
        }
        Command::AgentWhoami => {
            let me = connect()?.whoami()?;
            io.show(json, &me, format::whoami(&me));
        }
        Command::AgentSend { target, message, from, no_header, raw, now, enter } => {
            let message = message.unwrap_or_else(|| io.read_all());
            if !raw && message.is_empty() {
                return Err(ControlError::new(
                    400,
                    "invalid_request",
                    "Message cannot be empty (pass --raw to send a bare Enter keypress)",
                ));
            }
            let sent = connect()?.send(SendMessageParams {
                target_id: target,
                message,
                from_agent_id: from,
                no_header,
                raw,
                now,
                enter: Some(enter),
                ..Default::default()
            })?;
            io.show(json, &sent, format::sent(&sent));
        }
        Command::AgentReply { message, from, no_header, now } => {
            let message = message.unwrap_or_else(|| io.read_all());
            if message.is_empty() {
                return Err(ControlError::new(
                    400,
                    "invalid_request",
                    "Reply message cannot be empty",
                ));
            }
            let sent = connect()?.reply(message, from, no_header, now)?;
            io.show(json, &sent, format::sent(&sent));
        }
        Command::AgentRead { target, lines, raw: _ } => {
            let output = connect()?.read(&target, lines)?;
            io.show(json, &output, output.text.clone());
        }
        Command::AgentInbox { target, limit, pending } => {
            let inbox = connect()?.messages(target.as_deref(), limit, pending)?;
            io.show(json, &inbox, format::messages(&inbox));
        }
        Command::AgentWait { target, timeout_sec, wait_for } => {
            // A time too long to count is no limit at all.
            let timeout = (timeout_sec > 0.0)
                .then(|| Duration::try_from_secs_f64(timeout_sec).ok())
                .flatten();
            let result = connect()?.wait(&target, wait_for, timeout)?;
            io.show(json, &result, format::waited(&result));
            return Ok(result.exit_code);
        }
        Command::Review { base, worktree, request, request_file, agents, all } => {
            if schedule_env.on_host {
                return Err(ControlError::bad_request(
                    "Change review is not available on SSH hosts yet.",
                ));
            }
            let request = read_prompt_source(&request, request_file.as_deref(), io)?;
            let worktree =
                std::path::PathBuf::from(worktree.as_deref().unwrap_or(schedule_env.cwd));
            let config = AppConfig::load(schedule_env.paths);
            let resolver = PathResolver::default();
            let service = tempest_core::secrets::env_var_service()
                .map_err(|error| ControlError::bad_request(error.to_string()))?;
            let keychain = tempest_core::secrets::MacKeychain::new(service);
            let context = AgentContext {
                config: &config,
                resolver: &resolver,
                secrets: Some(&keychain),
                runner: &ProcessRunner,
            };
            let asked = ReviewRequest {
                base: base.as_deref(),
                request: request.as_deref(),
                reviewers: agents,
            };
            let report = change_review::run_review(&context, schedule_env.paths, &worktree, &asked)
                .map_err(|message| ControlError::new(422, "review_failed", message))?;
            show_review(io, json, &report, all);
        }
        Command::ReviewShow { id, all } => {
            let report = change_review::load_report(schedule_env.paths, &id)
                .map_err(|message| ControlError::not_found("review_not_found", message))?;
            show_review(io, json, &report, all);
        }
        Command::RunFanOut { prompt, prompt_file, agents, base, name, repo, from, no_header } => {
            let prompt_text = prompt_of(&Launch { prompt, prompt_file, ..Default::default() }, io)?
                .unwrap_or_default();
            let run = connect()?.fan_out(FanOutParams {
                prompt: prompt_text,
                contestants: agents,
                base,
                name,
                repo,
                from_agent_id: from,
                no_header,
            })?;
            io.show(json, &format::fan_out_run_json(&run), format::fan_out_run(&run));
        }
        Command::RunList { repo } => {
            let runs = connect()?.fan_out_runs(repo.as_deref())?;
            io.show(json, &json!({ "ok": true, "runs": runs }), format::fan_out_runs(&runs));
        }
        Command::RunShow { id } => {
            let run = connect()?.fan_out_run(&id)?;
            io.show(json, &format::fan_out_run_json(&run), format::fan_out_run(&run));
        }
        Command::SessionsList => {
            let control = connect()?;
            let session = tempest_hc::session_name();
            let sessions: Vec<Value> = control
                .sessions()?
                .iter()
                .map(|terminal| {
                    let label = |name: &str| terminal.labels.get(name).cloned();
                    json!({
                        "id": label(labels::TERMINAL).unwrap_or_else(|| terminal.address.clone()),
                        "pid": terminal.pid,
                        "kind": label(labels::KIND).unwrap_or_else(|| "terminal".into()),
                        "worktree": label(labels::WORKTREE).unwrap_or_else(|| "-".into()),
                        "startedAt": iso8601(terminal.created_ms),
                        "channel": session,
                    })
                })
                .collect();
            if json {
                io.json(&json!({ "ok": true, "sessions": sessions }));
            } else if sessions.is_empty() {
                io.line("No sessions are running in the background.");
            } else {
                let text = |value: &Value| match value {
                    Value::String(text) => text.clone(),
                    Value::Null => "-".to_owned(),
                    other => other.to_string(),
                };
                let rows: Vec<Vec<String>> = sessions
                    .iter()
                    .map(|session| {
                        ["id", "pid", "kind", "worktree", "startedAt", "channel"]
                            .iter()
                            .map(|field| text(&session[*field]))
                            .collect()
                    })
                    .collect();
                io.line(&format::table(
                    &["ID", "PID", "KIND", "WORKTREE", "STARTED", "CHANNEL"],
                    &rows,
                ));
            }
        }
        Command::SessionsStop { all: true, .. } => {
            let (stopped, remaining) = connect()?.stop_all_sessions()?;
            if json {
                io.json(
                    &json!({ "ok": remaining == 0, "stopped": stopped, "remaining": remaining }),
                );
            } else if remaining > 0 {
                let _ = writeln!(io.err, "Stopped {stopped}; {remaining} could not be stopped.");
            } else {
                io.line(&format!(
                    "Stopped {stopped} session{}.",
                    if stopped == 1 { "" } else { "s" }
                ));
            }
            return Ok(if remaining == 0 { ExitCode::Idle } else { ExitCode::Error });
        }
        Command::SessionsStop { id, .. } => {
            let id = id.unwrap_or_default();
            let stopped = connect()?.stop_session(&id)?;
            if json {
                io.json(&json!({ "ok": stopped, "id": id }));
            } else if stopped {
                io.line(&format!("Stopped {id}."));
            } else {
                let _ = writeln!(io.err, "No background session with id {id}.");
            }
            return Ok(if stopped { ExitCode::Idle } else { ExitCode::Error });
        }
        Command::ScheduleList { repo, enabled } => {
            let items = schedule::list_schedules(schedule_env, repo.as_deref(), enabled)?;
            io.show(json, &json!({ "ok": true, "schedules": items }), format::schedules(&items));
        }
        Command::ScheduleAdd {
            name,
            repo,
            worktree,
            new_worktree,
            base_branch,
            agent,
            model,
            effort,
            permission_mode,
            prompt,
            prompt_file,
            cadence,
            enabled,
        } => {
            let prompt =
                read_prompt_source(&prompt, prompt_file.as_deref(), io)?.unwrap_or_default();
            let target = match new_worktree {
                Some(name_pattern) => TargetSpec::NewWorktree { name_pattern, base_branch },
                None => TargetSpec::ExistingWorktree { worktree },
            };
            let created = schedule::add_schedule(
                schedule_env,
                AddScheduleParams {
                    name,
                    repo,
                    target,
                    agent,
                    model,
                    effort,
                    permission_mode,
                    prompt,
                    cadence,
                    enabled,
                },
            )?;
            io.show(json, &created, format::schedule_mutation("Created", &created));
        }
        Command::ScheduleEdit {
            target,
            name,
            repo,
            worktree,
            new_worktree,
            base_branch,
            agent,
            model,
            effort,
            permission_mode,
            prompt,
            prompt_file,
            cadence,
            enabled,
        } => {
            let prompt = read_prompt_source(&prompt, prompt_file.as_deref(), io)?;
            let (target_spec, base_branch_patch) = if let Some(name_pattern) = new_worktree {
                (Some(TargetSpec::NewWorktree { name_pattern, base_branch }), None)
            } else if worktree.is_some() {
                (Some(TargetSpec::ExistingWorktree { worktree }), base_branch.map(Some))
            } else {
                (None, base_branch.map(Some))
            };
            let updated = schedule::edit_schedule(
                schedule_env,
                &target,
                EditScheduleParams {
                    name,
                    repo,
                    target: target_spec,
                    base_branch: base_branch_patch,
                    agent,
                    model,
                    effort,
                    permission_mode,
                    prompt,
                    cadence,
                    enabled,
                },
            )?;
            io.show(json, &updated, format::schedule_mutation("Updated", &updated));
        }
        Command::ScheduleRemove { target } => {
            let removed = schedule::remove_schedule(schedule_env, &target)?;
            io.show(json, &removed, format::schedule_removed(&removed));
        }
        Command::ScheduleEnable { target } => {
            let updated = schedule::set_schedule_enabled(schedule_env, &target, true)?;
            io.show(json, &updated, format::schedule_mutation("Enabled", &updated));
        }
        Command::ScheduleDisable { target } => {
            let updated = schedule::set_schedule_enabled(schedule_env, &target, false)?;
            io.show(json, &updated, format::schedule_mutation("Paused", &updated));
        }
        Command::ScheduleRun { target, scheduled, force } => {
            let result = schedule::run_schedule(
                schedule_env,
                &target,
                RunScheduleOptions { scheduled, force, now_ms: None },
                connect,
            )?;
            io.show(json, &result, format::schedule_run(&result));
        }
        Command::ScheduleHistory { target, limit } => {
            let records = schedule::schedule_history(schedule_env, target.as_deref(), limit)?;
            io.show(
                json,
                &json!({ "ok": true, "runs": records }),
                format::schedule_history(&records),
            );
        }
        Command::BrowserList => {
            let resp = browser.tabs()?;
            if json {
                let tabs: Vec<Value> = resp
                    .tabs
                    .iter()
                    .map(|t| {
                        json!({
                            "tabId": t.tab_id,
                            "worktreePath": t.worktree_path,
                            "url": t.url,
                            "title": quote_page_title(&t.title),
                            "loading": t.loading,
                            "controlState": t.control_state,
                            "visible": t.visible,
                            "agentLabel": t.agent_label,
                        })
                    })
                    .collect();
                io.json(&json!({
                    "worktreePath": resp.worktree_path,
                    "untrustedPageContent": true,
                    "untrustedContentNotice": UNTRUSTED_CONTENT_NOTICE,
                    "tabs": tabs,
                }));
            } else {
                io.line(&format::browser_tabs(&resp));
            }
        }
        Command::BrowserOpen { url, focus, ephemeral } => {
            let resp = browser.open(url, focus, ephemeral)?;
            if json {
                let mut payload = json!({
                    "tabId": resp.tab_id,
                    "worktreePath": resp.worktree_path,
                    "url": resp.url,
                    "title": quote_page_title(&resp.title),
                    "controlState": resp.control_state,
                    "untrustedPageContent": true,
                    "untrustedContentNotice": UNTRUSTED_CONTENT_NOTICE,
                });
                if let Some(fwd) = &resp.forwarded {
                    payload["forwarded"] = serde_json::to_value(fwd).unwrap_or(Value::Null);
                }
                io.json(&payload);
            } else {
                io.line(&format!("Opened browser tab {} ({})", resp.tab_id, resp.url));
                if let Some(fwd) = &resp.forwarded {
                    io.line(&fwd.note);
                }
            }
        }
        Command::BrowserNavigate { tab_id, target } => {
            let resp = browser.navigate(tab_id, target)?;
            if json {
                let mut payload = json!({
                    "tabId": resp.tab_id,
                    "url": resp.url,
                    "title": quote_page_title(&resp.title),
                    "untrustedPageContent": true,
                    "untrustedContentNotice": UNTRUSTED_CONTENT_NOTICE,
                });
                if let Some(fwd) = &resp.forwarded {
                    payload["forwarded"] = serde_json::to_value(fwd).unwrap_or(Value::Null);
                }
                io.json(&payload);
            } else {
                io.line(&format!("Navigated {} -> {}", resp.tab_id, resp.url));
                if let Some(fwd) = &resp.forwarded {
                    io.line(&fwd.note);
                }
            }
        }
        Command::BrowserSnapshot { tab_id, selector, max_depth, interactive_only } => {
            let resp = browser.snapshot(tab_id, selector, max_depth, interactive_only)?;
            if json {
                io.json(&snapshot_to_safe_json(&resp));
            } else {
                io.line(&format_snapshot_quoted(&resp));
            }
        }
        Command::BrowserScreenshot { tab_id, element_ref, selector, rect, save_path } => {
            let mut resp = browser.screenshot(tab_id, element_ref, selector, rect)?;
            if let Some(dest) = save_path {
                resp.path = if browser.on_host {
                    crate::browser::export_screenshot_base64_to_path(&resp.data_base64, &dest)?
                } else {
                    crate::browser::export_screenshot_to_path(&resp.path, &dest)?
                };
            }
            if json {
                io.json(&screenshot_metadata_json(&resp, false));
            } else {
                let paused = if resp.page_paused { " (page paused)" } else { "" };
                io.line(&format!(
                    "Saved screenshot {} ({}x{}){paused}",
                    resp.path, resp.width, resp.height
                ));
            }
        }
        Command::BrowserConsole { tab_id, level, since, clear } => {
            let resp = browser.console(tab_id, level, since, clear)?;
            if json {
                io.json(&console_to_safe_json(&resp));
            } else {
                io.line(&format_console_quoted(&resp));
            }
        }
        Command::BrowserClick { tab_id, element_ref, selector, x, y } => {
            let resp = browser.click(tab_id, element_ref, selector, x, y)?;
            if json {
                io.json(&json!({
                    "tabId": resp.tab_id,
                    "url": resp.url,
                    "title": quote_page_title(&resp.title),
                    "detail": resp.detail,
                    "untrustedPageContent": true,
                    "untrustedContentNotice": UNTRUSTED_CONTENT_NOTICE,
                }));
            } else {
                io.line(&format!("{} ({})", resp.detail.as_deref().unwrap_or("Clicked"), resp.url));
            }
        }
        Command::BrowserType { tab_id, element_ref, selector, text, clear, submit } => {
            let resp = browser.type_text(tab_id, element_ref, selector, text, clear, submit)?;
            if json {
                io.json(&json!({
                    "tabId": resp.tab_id,
                    "url": resp.url,
                    "title": quote_page_title(&resp.title),
                    "detail": resp.detail,
                    "untrustedPageContent": true,
                    "untrustedContentNotice": UNTRUSTED_CONTENT_NOTICE,
                }));
            } else {
                io.line(&format!("{} ({})", resp.detail.as_deref().unwrap_or("Typed"), resp.url));
            }
        }
        Command::BrowserPress { tab_id, key, element_ref } => {
            let resp = browser.press(tab_id, key, element_ref)?;
            if json {
                io.json(&json!({
                    "tabId": resp.tab_id,
                    "url": resp.url,
                    "title": quote_page_title(&resp.title),
                    "detail": resp.detail,
                    "untrustedPageContent": true,
                    "untrustedContentNotice": UNTRUSTED_CONTENT_NOTICE,
                }));
            } else {
                io.line(&format!(
                    "{} ({})",
                    resp.detail.as_deref().unwrap_or("Pressed key"),
                    resp.url
                ));
            }
        }
        Command::BrowserWait { tab_id, selector, text, load, network_idle, timeout_ms } => {
            let resp = browser.wait(tab_id, selector, text, load, network_idle, timeout_ms)?;
            if json {
                io.json(&json!({
                    "tabId": resp.tab_id,
                    "url": resp.url,
                    "title": quote_page_title(&resp.title),
                    "matched": resp.matched,
                    "elapsedMs": resp.elapsed_ms,
                    "untrustedPageContent": true,
                    "untrustedContentNotice": UNTRUSTED_CONTENT_NOTICE,
                }));
            } else {
                io.line(&format!(
                    "Matched {} after {} ms ({})",
                    resp.matched, resp.elapsed_ms, resp.url
                ));
            }
        }
        Command::BrowserAskUser { tab_id, reason, url, timeout_secs } => {
            let resp = browser.request_user(tab_id, reason, url, timeout_secs)?;
            if json {
                io.json(&json!({
                    "outcome": resp.outcome,
                    "tabId": resp.tab_id,
                    "url": resp.url,
                    "title": quote_page_title(&resp.title),
                    "allowedOriginsAdded": resp.allowed_origins_added,
                    "untrustedPageContent": true,
                    "untrustedContentNotice": UNTRUSTED_CONTENT_NOTICE,
                }));
            } else {
                io.line(&format!("Handoff {:?} on {} ({})", resp.outcome, resp.tab_id, resp.url));
            }
        }
        Command::BrowserEval { tab_id, expression } => {
            let resp = browser.eval(tab_id, expression)?;
            if json {
                io.json(&eval_to_safe_json(&resp));
            } else {
                io.line(&format_eval_quoted(&resp));
            }
        }
        Command::BrowserClose { tab_id } => {
            let resp = browser.close(tab_id)?;
            if json {
                io.json(&resp);
            } else {
                io.line(&format!("Closed browser tab {}.", resp.tab_id));
            }
        }
        Command::BrowserForward { port } => {
            let resp = browser.forward(port)?;
            if json {
                io.json(&resp);
            } else {
                io.line(&resp.note);
            }
        }
        Command::BrowserForwards => {
            let resp = browser.forwards()?;
            if json {
                io.json(&resp);
            } else {
                io.line(&format::browser_forwards(&resp));
            }
        }
        Command::BrowserUnforward { port } => {
            let resp = browser.unforward(port)?;
            if json {
                io.json(&resp);
            } else {
                io.line(&format!(
                    "Stopped forward {}:{} (local port {}).",
                    resp.host, resp.remote_port, resp.local_port
                ));
            }
        }
    }
    Ok(ExitCode::Idle)
}

/// Run one command with an explicit [`ScheduleEnv`] and return the process's
/// exit code.
pub fn run_with_schedule(
    args: &[String],
    io: &mut Io,
    schedule_env: &ScheduleEnv<'_>,
    connect: &mut dyn FnMut() -> Result<Control, ControlError>,
) -> i32 {
    run_with_schedule_and_browser(args, io, schedule_env, connect, None)
}

/// Like [`run`], passing an explicit [`BrowserClient`] for `tempest browser` commands.
pub fn run_with_browser(
    args: &[String],
    io: &mut Io,
    connect: &mut dyn FnMut() -> Result<Control, ControlError>,
    browser: Option<BrowserClient>,
) -> i32 {
    let paths = Paths::from_env();
    let backend = default_scheduler();
    let notifier = SystemFailureNotifier;
    let cwd =
        std::env::current_dir().map(|cwd| cwd.to_string_lossy().into_owned()).unwrap_or_default();
    let schedule_env = ScheduleEnv {
        paths: &paths,
        backend: backend.as_ref(),
        tempest_binary: None,
        hc_session_override: None,
        connect_session: None,
        notifier: &notifier,
        on_host: false,
        cwd: &cwd,
    };
    run_with_schedule_and_browser(args, io, &schedule_env, connect, browser)
}

/// Run one command with explicit [`ScheduleEnv`] and optional [`BrowserClient`].
pub fn run_with_schedule_and_browser(
    args: &[String],
    io: &mut Io,
    schedule_env: &ScheduleEnv<'_>,
    connect: &mut dyn FnMut() -> Result<Control, ControlError>,
    browser: Option<BrowserClient>,
) -> i32 {
    let browser = browser.unwrap_or_else(|| {
        let on_host = std::env::var(tempest_core::agents::HOST_MACHINE_ENV)
            .ok()
            .is_some_and(|m| !m.trim().is_empty());
        BrowserClient::from_env(&Paths::from_env(), on_host, false)
    });
    let (json, outcome) = match args::parse(args) {
        Ok(parsed) => {
            (parsed.json, execute(parsed.command, parsed.json, io, schedule_env, connect, &browser))
        }
        Err(error) => (error.json, Err(ControlError::new(400, "invalid_args", error.message))),
    };
    match outcome {
        Ok(code) => code as i32,
        Err(error) => {
            if json {
                io.json(&json!({
                    "ok": false,
                    "code": error.code,
                    "error": error.message,
                    "exitCode": error.exit_code,
                }));
            } else {
                let safe = tempest_core::browser::snapshot::strip_terminal_escapes(&error.message);
                let _ = writeln!(io.err, "Error: {safe}");
            }
            error.exit_code as i32
        }
    }
}

/// Run one command and return the process's exit code. `connect` reaches
/// herdr-core; it is called only by commands that need it, so `--help`
/// works with nothing running.
pub fn run(
    args: &[String],
    io: &mut Io,
    connect: &mut dyn FnMut() -> Result<Control, ControlError>,
) -> i32 {
    run_with_browser(args, io, connect, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run a command that must not need herdr-core.
    fn offline(line: &str, stdin: &str) -> (i32, String, String) {
        let args: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut input = stdin.as_bytes();
        let mut io = Io { out: &mut out, err: &mut err, stdin: &mut input };
        let mut connect = || Err(ControlError::not_running());
        let code = run(&args, &mut io, &mut connect);
        (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
    }

    /// A repository whose branch changes one line, a scratch data folder
    /// whose settings name a stand-in `claude` that reports `findings`,
    /// and what `tempest <line>` printed there.
    fn review_in_scratch(findings: Value, line: &str) -> (i32, String, String) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("a.txt"), "one\nlet count = two;\nthree\n").unwrap();
        let git = |script: &str| {
            let ok = std::process::Command::new("sh")
                .args(["-c", script])
                .current_dir(&repo)
                .envs([
                    ("GIT_AUTHOR_NAME", "t"),
                    ("GIT_AUTHOR_EMAIL", "t@example.com"),
                    ("GIT_COMMITTER_NAME", "t"),
                    ("GIT_COMMITTER_EMAIL", "t@example.com"),
                ])
                .status()
                .unwrap()
                .success();
            assert!(ok, "{script}");
        };
        git(
            "git init -q -b main && git add -A && git commit -q -m base && git checkout -q -b work",
        );
        std::fs::write(repo.join("a.txt"), "one\nlet count = 2;\nthree\n").unwrap();

        let reply = dir.path().join("reply.json");
        let review = json!({ "summary": "Read it.", "findings": findings });
        std::fs::write(&reply, review.to_string()).unwrap();
        let pairs = dir.path().join("pairs.json");
        std::fs::write(&pairs, r#"{"pairs":[{"a":"A1","b":"B1"}]}"#).unwrap();
        let claude = dir.path().join("claude");
        let script = format!(
            "#!/bin/sh\ncase \"$(cat)\" in 'Two reviewers reviewed'*) cat '{}' ;; *) cat '{}' ;; esac\n",
            pairs.display(),
            reply.display()
        );
        std::fs::write(&claude, script).unwrap();
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();

        let paths = Paths::new(dir.path().join("data"));
        std::fs::create_dir_all(paths.root()).unwrap();
        std::fs::write(paths.config_file(), json!({ "claudePath": claude }).to_string()).unwrap();
        let backend = default_scheduler();
        let cwd = repo.to_string_lossy().into_owned();
        let env = ScheduleEnv {
            paths: &paths,
            backend: backend.as_ref(),
            tempest_binary: None,
            hc_session_override: None,
            connect_session: None,
            notifier: &SystemFailureNotifier,
            on_host: line.starts_with("host "),
            cwd: &cwd,
        };
        let line = line.trim_start_matches("host ");
        let args: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut input = "Use digits.".as_bytes();
        let mut io = Io { out: &mut out, err: &mut err, stdin: &mut input };
        let mut connect = || Err(ControlError::not_running());
        let code = run_with_schedule(&args, &mut io, &env, &mut connect);
        (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
    }

    fn review_finding(title: &str, consequence: &str) -> Value {
        json!({
            "title": title, "file": "a.txt", "line": 2, "failure_scenario": "A reader \u{1b}[31mexpects a word.",
            "consequence": consequence, "trigger": "normal_use", "origin": "introduced", "evidence": "let count = 2;"
        })
    }

    #[test]
    fn review_runs_without_tempest_and_shows_only_what_needs_doing() {
        let findings = json!([
            review_finding("Digit where a word was", "wrong_result"),
            review_finding("Odd choice of digit", "style"),
        ]);
        // Both reviewers are the one stand-in, so they agree on everything.
        let (code, out, err) =
            review_in_scratch(findings.clone(), "review --agent claude --request-file -");
        assert_eq!((code, err.as_str()), (0, ""));
        assert!(out.contains("1 file, +1 -1 against main"), "{out}");
        assert!(out.contains("Reviewers: Claude 1, Claude 2"), "{out}");
        assert!(
            out.contains("Must fix (1)\n  F1 [major] a.txt:2 — Digit where a word was"),
            "{out}"
        );
        // What a reviewer wrote cannot colour or move the terminal.
        assert!(out.contains("A reader expects a word.") && !out.contains('\u{1b}'), "{out}");
        assert!(out.contains("Not shown: 2 style."), "{out}");
        assert!(!out.contains("Odd choice of digit"), "{out}");

        let (_, out, _) = review_in_scratch(findings.clone(), "review --agent claude --all");
        assert!(out.contains("Odd choice of digit"), "{out}");

        let (_, out, _) = review_in_scratch(findings, "review --agent claude --json");
        let value: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            (&value["ok"], &value["mustFix"], &value["worthALook"]),
            (&json!(true), &json!(1), &json!(0))
        );
        assert_eq!(value["withheld"], json!({ "style": 2 }));
        assert_eq!(value["review"]["findings"].as_array().unwrap().len(), 1);
        assert_eq!(value["review"]["findings"][0]["tier"], "must_fix");
    }

    #[test]
    fn findings_cut_for_length_are_counted_and_listed_on_request() {
        // Seven that the two runs are not told to pair: five are shown.
        let many: Vec<Value> =
            (0..4).map(|n| review_finding(&format!("Defect {n}"), "wrong_result")).collect();
        let (_, out, _) = review_in_scratch(json!(many), "review --agent claude");
        // One pair (the stand-in pairs the first of each), then 3 + 3 alone.
        assert!(out.contains("Must fix (1)") && out.contains("Worth a look (5)"), "{out}");
        assert!(
            out.contains("Not shown: 1 more from one reviewer only. `tempest review show"),
            "{out}"
        );
        let (_, out, _) = review_in_scratch(json!(many), "review --agent claude --all");
        assert!(out.contains("past the first 5 such findings"), "{out}");
    }

    #[test]
    fn review_says_when_there_is_nothing_to_fix_or_nothing_to_review() {
        let (code, out, _) = review_in_scratch(json!([]), "review --agent claude");
        assert_eq!(code, 0);
        assert!(out.contains("No findings. Nothing here needs fixing"), "{out}");

        let (code, _, err) = review_in_scratch(json!([]), "review --agent claude --base nope");
        assert_eq!(code, 1);
        assert!(err.contains("no branch or commit named nope"), "{err}");

        let (code, _, err) = review_in_scratch(json!([]), "host review");
        assert_eq!(code, 1);
        assert!(err.contains("SSH hosts"), "{err}");

        let (code, _, err) = review_in_scratch(json!([]), "review show cr-none");
        assert_eq!(code, 1);
        assert!(err.contains("There is no review cr-none"), "{err}");
    }

    #[test]
    fn help_and_the_manual_need_nothing_running() {
        let (code, out, err) = offline("--help", "");
        assert_eq!((code, err.as_str()), (0, ""));
        assert!(out.starts_with("Tempest CLI — control coding agents"));
        let (code, out, _) = offline("--skill", "");
        assert_eq!(code, 0);
        assert!(out.starts_with("# Tempest CLI (`tempest`)"));
        let (_, out, _) = offline("manual --json", "");
        let value: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["ok"], true);
        assert!(value["manual"].as_str().unwrap().contains("agent wait"));
    }

    #[test]
    fn mistakes_exit_1_as_text_or_json() {
        let (code, out, err) = offline("agent read", "");
        assert_eq!(code, 1);
        assert_eq!(out, "");
        assert_eq!(err, "Error: Usage: tempest agent read <id> [--lines <N>] [--raw] [--json]\n");

        let (code, out, err) = offline("agent read --json", "");
        assert_eq!((code, err.as_str()), (1, ""));
        let value: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["ok"], false);
        assert_eq!(value["code"], "invalid_args");
        assert_eq!(value["exitCode"], 1);

        // An empty message is caught before anything is asked of the core.
        let (code, _, err) = offline("agent send a1 --stdin", "\n");
        assert_eq!(code, 1);
        assert!(err.contains("Message cannot be empty"), "{err}");
    }

    #[test]
    fn a_core_that_cannot_be_reached_is_an_error() {
        let (code, out, err) = offline("agent list", "");
        assert_eq!((code, out.as_str()), (1, ""));
        assert_eq!(err, "Error: Could not connect to Tempest control API (is Tempest running?).\n");
        let (_, out, _) = offline("repo list --json", "");
        let value: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["code"], "tempest_not_running");
    }
}
