//! Running a `tempest` command: parse, carry out, print, and say how the
//! process should exit. Output and exit codes match Tempest 2.

use std::io::{Read, Write};
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};
use tempest_claude_cloud::{
    CloudClient, CreateCloudSessionRequest, CreateManagedSessionRequest, ManagedRepoMount,
    SessionSource, pending_tool_approvals,
};
use tempest_core::change_review::{self, ReviewReport};
use tempest_core::config::Paths;
use tempest_core::schedule::default_scheduler;
use tempest_hc::labels;

use crate::args::{self, Command, Launch, ReviewSecondOpinionAction, ReviewStatsAction};
use crate::browser::{
    BrowserClient, console_to_safe_json, eval_to_safe_json, format_console_quoted,
    format_eval_quoted, format_snapshot_quoted, quote_page_title, screenshot_metadata_json,
    snapshot_to_safe_json,
};
use crate::cloud;
use crate::format;
use crate::manual::{HELP_TEXT, SKILL_MANUAL};
use crate::old_names;
use crate::review;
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
            .map_or_else(|_| "null".to_owned(), |value| terminal_json(&old_names::add(value)));
        let _ = writeln!(self.out, "{text}");
    }

    /// Say on standard error what went wrong.
    fn error(&mut self, error: &ControlError) {
        let safe = tempest_core::browser::snapshot::strip_terminal_escapes(&error.message);
        let _ = writeln!(self.err, "Error: {safe}");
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
        omlx: launch.omlx,
        permission_mode: None,
        refuse_bypass: false,
        request_id: None,
        label: launch.label.clone(),
        focus: launch.focus,
        notify_on_complete: launch.notify_on_complete,
        from_agent_id: launch.from.clone(),
        no_header: launch.no_header,
        schedule_id: None,
        schedule_run_id: None,
    })
}

/// Print a change review. What it withheld is counted, and listed only
/// when asked for: an agent shown a minor finding tends to act on it.
fn show_review(io: &mut Io, json: bool, report: &ReviewReport, all: bool) {
    let value = review::report_json(report, all);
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
    cloud_client: &CloudClient,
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
            place,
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
                omlx: agent.omlx,
                label: agent.label,
                focus: agent.focus,
                notify_on_complete: agent.notify_on_complete,
                from_agent_id: agent.from_agent_id,
                no_header: agent.no_header,
                place,
            })?;
            io.show(json, &created.to_json(), format::created_worktree(&created));
            if let Some(failure) = created.launch_failure() {
                // As JSON, the result is the error too.
                if !json {
                    io.error(&failure);
                }
                return Ok(failure.exit_code);
            }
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
        Command::AgentRead { target, lines, raw } => {
            let output = connect()?.read(&target, lines, raw)?;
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
        Command::Arch { worktree, action } => {
            use crate::args::ArchAction;
            use tempest_core::arch::{check, move_item};
            if schedule_env.on_host {
                return Err(ControlError::bad_request(
                    "Run tempest arch in the host checkout directly.",
                ));
            }
            let cwd = std::path::Path::new(schedule_env.cwd);
            let root = match &worktree {
                Some(path) => cwd.join(path),
                None => cwd
                    .ancestors()
                    .find(|dir| {
                        dir.join(tempest_core::arch::config::ARCHITECTURE).is_file()
                            || dir.join(".git").exists()
                    })
                    .unwrap_or(cwd)
                    .to_owned(),
            };
            let root = root.as_path();
            let directory = schedule_env.paths.root().join("cache");
            let cache = Some(directory.as_path());
            use self::arch_line as clean;
            let error = |msg: String| ControlError::new(422, "arch_failed", clean(&msg));
            match action {
                ArchAction::Survivor { apply, tree } => {
                    let report = tempest_core::arch::gardener::finish_survivor(
                        &cwd.join(tree),
                        worktree.as_ref().map(|_| root),
                        schedule_env.paths,
                        apply,
                    )
                    .map_err(error)?;
                    io.show(
                        json,
                        &report,
                        clean(&format!(
                            "{} {} {}",
                            report.status,
                            report.worktree.display(),
                            report.commit.as_deref().unwrap_or("")
                        )),
                    );
                }
                ArchAction::Garden { max_candidates, dry_run, runs_dir, html_out } => {
                    use tempest_core::arch::gardener::{GardenOptions, garden};
                    use tempest_core::config::{
                        AppConfig, PathResolver, RepoSettingsStore, home_dir,
                    };
                    use tempest_core::pr::understanding::{AgentContext, ProcessRunner};
                    let config = AppConfig::load(schedule_env.paths);
                    let resolver = PathResolver::default();
                    let service = tempest_core::secrets::env_var_service()
                        .map_err(|e| error(e.to_string()))?;
                    let keychain = tempest_core::secrets::MacKeychain::new(service);
                    let ctx = AgentContext {
                        config: &config,
                        resolver: &resolver,
                        runner: &ProcessRunner,
                        secrets: Some(&keychain),
                    };
                    // Git's first worktree is the primary repository, even when invoked from a ticket.
                    let listing = std::process::Command::new("git")
                        .current_dir(root)
                        .args(["worktree", "list", "--porcelain", "-z"])
                        .output()
                        .map_err(|e| error(e.to_string()))?;
                    let primary = std::str::from_utf8(&listing.stdout)
                        .ok()
                        .and_then(|s| s.split('\0').next()?.strip_prefix("worktree "))
                        .ok_or_else(|| {
                            error("Could not resolve repository worktree directory".into())
                        })?;
                    let options = GardenOptions {
                        runs_dir: runs_dir
                            .map(|s| cwd.join(s))
                            .unwrap_or_else(|| home_dir().join("tempest/arch-runs")),
                        worktrees_dir: std::path::Path::new(&config.worktree_root)
                            .join(tempest_core::worktree::repo_slug(primary)),
                        max_candidates,
                        dry_run,
                        html_out: html_out.map(|s| cwd.join(s)),
                        prepare_cmd: Some(
                            RepoSettingsStore::load(schedule_env.paths).get(primary).prepare_script,
                        ),
                    };
                    let reports =
                        garden(root, &options, schedule_env.paths, &ctx).map_err(error)?;
                    if json {
                        io.json(&reports)
                    } else {
                        for r in reports {
                            io.line(&garden_summary(&r));
                        }
                    }
                }
                ArchAction::Init { deterministic, dry_run, no_freeze, mermaid } => {
                    use tempest_core::arch::init::{InitOptions, initialize};
                    use tempest_core::config::{AppConfig, PathResolver};
                    use tempest_core::pr::understanding::{
                        AgentContext, ProcessRunner, ReviewAgentKind,
                    };
                    let options = InitOptions {
                        dry_run,
                        no_freeze,
                        diagram: mermaid.is_some(),
                        diagram_path: mermaid.filter(|s| !s.is_empty()).map(|p| cwd.join(p)),
                    };
                    let config = AppConfig::load(schedule_env.paths);
                    let resolver = PathResolver::default();
                    let context = AgentContext {
                        config: &config,
                        resolver: &resolver,
                        secrets: None,
                        runner: &ProcessRunner,
                    };
                    let agent = if deterministic {
                        None
                    } else {
                        ReviewAgentKind::available_agents(&config, &resolver)
                            .into_iter()
                            .find(|a| matches!(a, ReviewAgentKind::Claude | ReviewAgentKind::Codex))
                    };
                    let report = initialize(root, cache, &options, agent.map(|a| (&context, a)))
                        .map_err(error)?;
                    if json {
                        io.json(&report)
                    } else {
                        if options.dry_run {
                            io.line(&tempest_core::browser::snapshot::strip_terminal_escapes(
                                &report.architecture_toml,
                            ));
                        }
                        io.line(&format!("{} modules across {} files in {} ms ({}). {} legacy edges and {} cycles.",report.module_count,report.files,report.elapsed_ms,clean(&report.refinement),report.legacy_edges,report.legacy_cycles));
                        if let Some(path) = &options.diagram_path {
                            io.line(&clean(&format!("Diagram saved to {}", path.display())));
                        } else if let Some(diagram) = &report.mermaid {
                            io.line(&tempest_core::browser::snapshot::strip_terminal_escapes(
                                diagram,
                            ));
                        }
                    }
                }
                ArchAction::Scan { limit, witness } => {
                    let candidates = tempest_core::arch::scan::scan(root, cache, limit, witness)
                        .map_err(error)?;
                    if json {
                        io.json(&candidates);
                    } else if candidates.is_empty() {
                        io.line("No architecture candidates.");
                    } else {
                        for c in candidates {
                            io.line(&clean(&format!(
                                "{:.2} {:?} {}  {}",
                                c.score,
                                c.signal_kind,
                                c.files.join(", "),
                                c.evidence
                            )));
                        }
                    }
                }
                ArchAction::Check { base, require_tight } => {
                    let report = match base {
                        Some(rev) => check::check_diff(root, &rev, cache, require_tight),
                        None => check::check_workspace(root, cache, require_tight),
                    }
                    .map_err(error)?;
                    if json {
                        io.json(&report);
                    } else {
                        for finding in &report.violations {
                            match finding {
                                check::Violation::Edge { edge, line, module, remediation } => io
                                    .line(&clean(&format!(
                                        "{}:{line} → {} ({:?}, {module}) {remediation}",
                                        edge.from_file, edge.to_file, edge.kind
                                    ))),
                                check::Violation::Cycle { component, .. } => {
                                    io.line(&clean(&format!(
                                        "Cycle with {} internal edges: {}",
                                        component.max_edges,
                                        component
                                            .members
                                            .iter()
                                            .cloned()
                                            .collect::<Vec<_>>()
                                            .join(", ")
                                    )))
                                }
                            }
                        }
                        if report.stale_ratchet {
                            io.line("Legacy allowances can be tightened. Run tempest arch ratchet --tighten.");
                        }
                        if report.passed() {
                            io.line("Architecture check passed.");
                        }
                    }
                    return Ok(if report.passed() { ExitCode::Idle } else { ExitCode::Error });
                }
                ArchAction::Ratchet { freeze } => {
                    let result = if freeze {
                        check::freeze_ratchet(root, cache)
                    } else {
                        check::tighten_ratchet(root, cache)
                    }
                    .map_err(error)?;
                    io.show(
                        json,
                        &result,
                        format!(
                            "Saved {} legacy edges and {} cycles.",
                            result.allowed_legacy_edges.len(),
                            result.allowed_legacy_sccs.len()
                        ),
                    );
                }
                ArchAction::Move { from, to, dry_run } => {
                    let report =
                        move_item::move_file_and_rewrite_imports(root, &from, &to, dry_run, cache)
                            .map_err(error)?;
                    let action = if dry_run { "Would change" } else { "Changed" };
                    io.show(
                        json,
                        &report,
                        clean(&format!("{action} {}", report.files_changed.join(", "))),
                    );
                }
            }
        }
        Command::Review { base, worktree, request, request_file, agents, backend, all, full } => {
            let request = read_prompt_source(&request, request_file.as_deref(), io)?;
            let machine = std::env::var(tempest_core::agents::HOST_MACHINE_ENV).ok();
            let machine = machine.as_deref().map(str::trim).filter(|_| schedule_env.on_host);
            let named = worktree.as_deref().unwrap_or(schedule_env.cwd);
            let ask = review::Ask {
                worktree: std::path::PathBuf::from(review::worktree_here(named, machine)?),
                base,
                request,
                agents,
                id: None,
                source: tempest_core::review_stats::ReviewSource::Cli,
                full,
                backend,
            };
            let ran = if schedule_env.on_host {
                review::run_on_host(schedule_env.paths, &review::HostKeys::kept(), &ask)
            } else {
                review::run(schedule_env.paths, &ask)
            };
            let report = ran.map_err(|message| ControlError::new(422, "review_failed", message))?;
            show_review(io, json, &report, all);
        }
        Command::ReviewBackend { backend, endpoint, clear_endpoint, model, clear_model } => {
            let wants_update = backend.is_some()
                || clear_endpoint
                || endpoint.is_some()
                || clear_model
                || model.is_some();
            // Validate CLI arguments before touching disk or acquiring the lock.
            let normalized_endpoint = if let Some(raw_ep) = endpoint {
                let Some(normalized) =
                    tempest_core::config::normalize_loopback_http_endpoint(&raw_ep)
                else {
                    return Err(ControlError::new(
                        400,
                        "invalid_endpoint",
                        "Invalid local oMLX endpoint: must be a loopback http:// URL with no credentials or path (e.g. http://127.0.0.1:8989).",
                    ));
                };
                Some(normalized)
            } else {
                None
            };
            let normalized_model = if let Some(raw_model) = model {
                let trimmed = raw_model.trim();
                if trimmed.is_empty()
                    || trimmed.starts_with('-')
                    || trimmed.chars().any(char::is_control)
                {
                    return Err(ControlError::new(
                        400,
                        "invalid_model",
                        format!("'{raw_model}' is not a valid oMLX model ID."),
                    ));
                }
                Some(trimmed.to_owned())
            } else {
                None
            };
            let (config, changed) = if wants_update {
                // Pre-migrate any legacy plaintext `changeReviewLocalOmlx.apiKey`
                // OUTSIDE `config.json.lock` so a pending Keychain prompt never
                // blocks unrelated config writers (F10/F1/F3).
                let pre_migrated_key = tempest_core::config::AppConfig::load(schedule_env.paths)
                    .legacy_change_review_local_omlx_api_key;
                let wrote_pre_key = if let Some(legacy_key) = pre_migrated_key.as_deref() {
                    migrate_legacy_key_before_save(
                        tempest_core::secrets::MacKeychain::from_env(),
                        Some(legacy_key),
                    )
                    .map_err(|err| ControlError::new(500, "save_failed", err.to_string()))?
                } else {
                    false
                };
                let update_res = tempest_core::config::AppConfig::update_locked(
                    schedule_env.paths,
                    |config| {
                        // Only clear `legacy_change_review_local_omlx_api_key` when
                        // disk still matches the exact key we migrated outside the
                        // lock; if another writer concurrently replaced it with a
                        // different legacy key, abort instead of erasing the
                        // replacement key or blocking inside the lock (F7/F10/F3).
                        if config.legacy_change_review_local_omlx_api_key.is_some() {
                            if config.legacy_change_review_local_omlx_api_key == pre_migrated_key {
                                config.clear_legacy_change_review_local_omlx_api_key();
                            } else {
                                return Err(std::io::Error::new(
                                    std::io::ErrorKind::AlreadyExists,
                                    "config.json changed concurrently with a new legacy changeReviewLocalOmlx.apiKey; please retry the command.",
                                ));
                            }
                        }
                        if let Some(new_backend) = backend {
                            config.set_change_review_backend(new_backend);
                        }
                        if clear_endpoint
                            || normalized_endpoint.is_some()
                            || clear_model
                            || normalized_model.is_some()
                        {
                            let mut local =
                                config.change_review_local_omlx.clone().unwrap_or_default();
                            if clear_endpoint {
                                local.endpoint = None;
                                config.clear_invalid_change_review_local_omlx_endpoint();
                            } else if let Some(ep) = normalized_endpoint {
                                local.endpoint = Some(ep);
                                config.clear_invalid_change_review_local_omlx_endpoint();
                            }
                            if clear_model {
                                local.model = None;
                            } else if let Some(m) = normalized_model {
                                local.model = Some(m);
                            }
                            config.change_review_local_omlx = local.normalized();
                        }
                        Ok::<_, std::io::Error>((true, true))
                    },
                );
                if let Err(err) = &update_res
                    && wrote_pre_key
                    && err.kind() == std::io::ErrorKind::AlreadyExists
                    && let Some(stale_key) = pre_migrated_key.as_deref()
                    && let Ok(keychain) = tempest_core::secrets::MacKeychain::from_env()
                {
                    // Roll back our stale write ONLY if Keychain still holds it
                    // so a concurrent replacement key on disk can migrate cleanly (F3/F7).
                    tempest_core::secrets::rollback_legacy_omlx_api_key(&keychain, stale_key);
                }
                update_res.map_err(|err| ControlError::new(500, "save_failed", err.to_string()))?
            } else {
                // F11: read-only `tempest review backend` queries also migrate
                // and scrub any legacy plaintext `apiKey` when Keychain is
                // available, without failing the query if Keychain is locked.
                let config = try_migrate_legacy_key_on_read(
                    schedule_env.paths,
                    tempest_core::secrets::MacKeychain::from_env(),
                );
                (config, false)
            };
            let active = config.change_review_backend();
            let endpoint_invalid = config.change_review_local_omlx_endpoint_invalid();
            let resolved_endpoint =
                (!endpoint_invalid).then(|| config.change_review_local_omlx_endpoint());
            let resolved_model = config.change_review_local_omlx_model();
            let payload = json!({
                "ok": true,
                "backend": active.key(),
                "label": active.label(),
                "localOmlx": {
                    "endpoint": resolved_endpoint,
                    "endpointInvalid": endpoint_invalid,
                    "model": resolved_model,
                },
                "updated": changed,
            });
            let endpoint_line = match resolved_endpoint.as_deref() {
                Some(ep) => ep.to_owned(),
                None => format!(
                    "(invalid in config.json; fix with --endpoint or --clear-endpoint — default {})",
                    tempest_core::config::DEFAULT_CHANGE_REVIEW_OMLX_ENDPOINT
                ),
            };
            let text = format!(
                "Change Review backend: {} ({})\nLocal oMLX endpoint: {}\nLocal oMLX model: {}",
                active.label(),
                active.key(),
                endpoint_line,
                resolved_model,
            );
            io.show(json, &payload, text);
        }
        Command::ReviewShow { id, all } => {
            let report = change_review::load_report(schedule_env.paths, &id)
                .map_err(|message| ControlError::not_found("review_not_found", message))?;
            show_review(io, json, &report, all);
        }
        Command::ReviewFollowUp { id, finding, action, reference } => {
            let done = review::follow_up(
                schedule_env.paths,
                schedule_env.on_host,
                &id,
                &finding,
                action.as_deref(),
                reference.as_deref(),
            )?;
            let said = |key: &str| done[key].as_str().map(str::to_owned);
            let text = [
                said("details").or_else(|| said("title")),
                said("prompt"),
                said("ticketBody"),
                said("next"),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("\n\n");
            let text = tempest_core::browser::snapshot::strip_terminal_escapes(&text);
            io.show(json, &done, text);
        }
        Command::ReviewStats { action } => {
            let config = tempest_core::config::AppConfig::load(schedule_env.paths);
            match action {
                ReviewStatsAction::Status => {
                    let info = tempest_core::review_stats::status(
                        schedule_env.paths,
                        config.review_telemetry_enabled(),
                    );
                    let text = format!(
                        "Review statistics: {}\nLog: {}\nEvents: {} ({} PR Review, {} Change Review)\nSize: {} bytes",
                        if info.enabled { "enabled (opt-in)" } else { "disabled (opt-in)" },
                        info.log_path,
                        info.event_count,
                        info.pr_review_events,
                        info.change_review_events,
                        info.size_bytes,
                    );
                    io.show(json, &json!({ "ok": true, "status": info }), text);
                }
                ReviewStatsAction::Summary { redact } => {
                    let bundle = tempest_core::review_stats::build_bundle(
                        &schedule_env.paths.review_telemetry_file(),
                        redact,
                    );
                    let text = tempest_core::review_stats::format_bundle_markdown(&bundle);
                    io.show(json, &json!({ "ok": true, "bundle": bundle }), text);
                }
                ReviewStatsAction::Export { output, redact } => {
                    let output_path = output.as_deref().map(std::path::Path::new);
                    let exported = tempest_core::review_stats::export_bundle_files(
                        schedule_env.paths,
                        output_path,
                        redact,
                    )
                    .map_err(|message| ControlError::new(500, "export_failed", message))?;
                    let text = format!(
                        "Exported {} {} review event(s):\n  JSON:     {}\n  Markdown: {}",
                        exported.event_count,
                        if exported.redacted { "redacted" } else { "unredacted" },
                        exported.json_path.display(),
                        exported.markdown_path.display(),
                    );
                    io.show(json, &json!({ "ok": true, "export": exported }), text);
                }
                ReviewStatsAction::Clear => {
                    let cleared =
                        tempest_core::review_stats::clear_telemetry(schedule_env.paths)
                            .map_err(|message| ControlError::new(500, "clear_failed", message))?;
                    let text = if cleared {
                        "Cleared local review statistics.".to_owned()
                    } else {
                        "No local review statistics to clear.".to_owned()
                    };
                    io.show(json, &json!({ "ok": true, "cleared": cleared }), text);
                }
            }
        }
        Command::ReviewSecondOpinion { action } => {
            let config = tempest_core::config::AppConfig::load(schedule_env.paths);
            let enabled = config.change_review_second_opinion_enabled();
            let log_path = schedule_env.paths.change_review_second_opinion_file();
            match action {
                ReviewSecondOpinionAction::Status => {
                    let info = change_review::second_opinion::status(&log_path, enabled);
                    let text = format!(
                        "Change Review second opinion (shadow trial): {}\nModel: {} (effort: {})\nLog: {}\nRecords: {} review(s), {} owner decision(s)\nSize: {} bytes",
                        if info.enabled { "enabled (opt-in)" } else { "disabled (opt-in)" },
                        info.model,
                        info.effort,
                        info.log_path,
                        info.review_records,
                        info.owner_decision_records,
                        info.size_bytes,
                    );
                    io.show(json, &json!({ "ok": true, "status": info }), text);
                }
                ReviewSecondOpinionAction::Summary => {
                    let info = change_review::second_opinion::status(&log_path, enabled);
                    let summary = change_review::second_opinion::summarize(&log_path);
                    let text = change_review::second_opinion::format_summary(&info, &summary);
                    io.show(json, &json!({ "ok": true, "status": info, "summary": summary }), text);
                }
                ReviewSecondOpinionAction::Clear => {
                    let cleared = change_review::second_opinion::clear(&log_path)
                        .map_err(|message| ControlError::new(500, "clear_failed", message))?;
                    let text = if cleared {
                        "Cleared local Change Review second-opinion shadow metrics.".to_owned()
                    } else {
                        "No local Change Review second-opinion shadow metrics to clear.".to_owned()
                    };
                    io.show(json, &json!({ "ok": true, "cleared": cleared }), text);
                }
            }
        }
        Command::RunFanOut {
            prompt,
            prompt_file,
            agents,
            base,
            name,
            repo,
            from,
            no_header,
            place,
        } => {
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
                place,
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
        Command::CloudStatus => {
            let status = cloud_client.auth_status(true);
            io.show(json, &json!({ "ok": true, "status": status }), cloud::format_status(&status));
        }
        Command::CloudList { source, archived } => {
            if let Some(src) = source {
                let sessions = cloud_client
                    .list_sessions_for(src, archived, true)
                    .map_err(cloud::map_cloud_error)?;
                let listed =
                    tempest_claude_cloud::ListSessionsResult { sessions, warnings: Vec::new() };
                io.show(
                    json,
                    &json!({ "ok": true, "sessions": listed.sessions, "warnings": listed.warnings }),
                    cloud::format_sessions(&listed),
                );
            } else {
                let listed = cloud_client.list_sessions(None, archived, true);
                if listed.sessions.is_empty() && !listed.warnings.is_empty() {
                    return Err(ControlError::new(
                        502,
                        "cloud_list_failed",
                        listed.warnings.join("; "),
                    ));
                }
                io.show(
                    json,
                    &json!({ "ok": true, "sessions": listed.sessions, "warnings": listed.warnings }),
                    cloud::format_sessions(&listed),
                );
            }
        }
        Command::CloudShow { id, source } => {
            let src = cloud::resolve_source(cloud_client, &id, source);
            let session =
                cloud_client.get_session(src, &id, true).map_err(cloud::map_cloud_error)?;
            let events =
                cloud_client.list_events(src, &id, true).map_err(cloud::map_cloud_error)?;
            let pending = pending_tool_approvals(&events);
            io.show(
                json,
                &json!({
                    "ok": true,
                    "session": session,
                    "events": events,
                    "pendingApprovals": pending,
                }),
                cloud::format_session_detail(&session, &events),
            );
        }
        Command::CloudEvents { id, source } => {
            let src = cloud::resolve_source(cloud_client, &id, source);
            let events =
                cloud_client.list_events(src, &id, true).map_err(cloud::map_cloud_error)?;
            io.show(
                json,
                &json!({ "ok": true, "sessionId": id, "events": events }),
                cloud::format_events(&events),
            );
        }
        Command::CloudCreate {
            source,
            prompt,
            prompt_file,
            title,
            repo,
            branch,
            repo_token_env,
            model,
            agent_id,
            environment_id,
        } => {
            let prompt = read_prompt_source(&prompt, prompt_file.as_deref(), io)?;
            let src = match source {
                Some(explicit) => explicit,
                None if agent_id.is_some() || repo_token_env.is_some() => {
                    SessionSource::ManagedAgent
                }
                None => {
                    let st = cloud_client.auth_status(true);
                    if st.claude_code_connected {
                        SessionSource::ClaudeCodeCloud
                    } else if st.claude_code_source.is_some() {
                        // Do not silently route a Cloud session to Managed Agents
                        // when Claude Code Cloud is configured but temporarily
                        // unreachable or rejected.
                        let reason = st.claude_code_note.unwrap_or_else(|| {
                            "Claude Code Cloud credentials could not be verified".into()
                        });
                        return Err(ControlError::new(
                            503,
                            "cloud_unavailable",
                            format!(
                                "Claude Code Cloud is configured but unavailable ({reason}). Pass --source managed to create a Managed Agents session instead."
                            ),
                        ));
                    } else if st.managed_agents_connected {
                        SessionSource::ManagedAgent
                    } else {
                        SessionSource::ClaudeCodeCloud
                    }
                }
            };
            let (session, prompt_error) = match src {
                SessionSource::ClaudeCodeCloud => {
                    let prompt = prompt.ok_or_else(|| {
                        ControlError::bad_request(
                            "A prompt is required to create a Claude Code Cloud session (pass --prompt or a positional message).",
                        )
                    })?;
                    let s = cloud_client
                        .create_cloud_session(
                            &CreateCloudSessionRequest {
                                prompt,
                                title,
                                environment_id,
                                repo_url: repo,
                                branch,
                                model,
                            },
                            true,
                        )
                        .map_err(cloud::map_cloud_error)?;
                    (s, None)
                }
                SessionSource::ManagedAgent => {
                    if branch.is_some() && repo.is_none() {
                        return Err(ControlError::bad_request(
                            "--branch requires --repo when creating a Managed Agents session.",
                        ));
                    }
                    if repo_token_env.is_some() && repo.is_none() {
                        return Err(ControlError::bad_request(
                            "--repo-token-env requires --repo when creating a Managed Agents session.",
                        ));
                    }
                    let repo_token = match repo_token_env.as_deref() {
                        Some(var) => {
                            let val = std::env::var(var)
                                .ok()
                                .map(|v| v.trim().to_owned())
                                .filter(|v| !v.is_empty())
                                .ok_or_else(|| {
                                    ControlError::bad_request(format!(
                                        "Environment variable {var} is not set or empty for --repo-token-env."
                                    ))
                                })?;
                            Some(val)
                        }
                        None => None,
                    };
                    let agent_id = match agent_id {
                        Some(id) => id,
                        None => cloud_client
                            .list_managed_agents()
                            .map_err(cloud::map_cloud_error)?
                            .into_iter()
                            .next()
                            .map(|a| a.id)
                            .ok_or_else(|| {
                                ControlError::bad_request(
                                    "No Managed Agents found on this account; pass --agent <id> or create an agent in Anthropic Console.",
                                )
                            })?,
                    };
                    let environment_id = match environment_id {
                        Some(id) => id,
                        None => cloud_client
                            .list_environments(SessionSource::ManagedAgent, true)
                            .map_err(cloud::map_cloud_error)?
                            .into_iter()
                            .next()
                            .map(|e| e.id)
                            .ok_or_else(|| {
                                ControlError::bad_request(
                                    "No Managed Agents environments found; pass --env <id>.",
                                )
                            })?,
                    };
                    let repo_mount = repo.map(|url| ManagedRepoMount {
                        url,
                        mount_path: "/workspace/repo".into(),
                        branch,
                        authorization_token: repo_token,
                    });
                    let created = cloud_client
                        .create_managed_session(&CreateManagedSessionRequest {
                            agent_id,
                            environment_id,
                            title,
                            model,
                            prompt,
                            repo: repo_mount,
                        })
                        .map_err(cloud::map_cloud_error)?;
                    (created.session, created.prompt_error)
                }
            };
            if let Some(prompt_err) = prompt_error {
                io.show(
                    json,
                    &json!({
                        "ok": false,
                        "session": session,
                        "error": format!("Session {} was created, but sending the initial prompt failed: {prompt_err}", session.id),
                    }),
                    format!(
                        "Created {} session {}, but sending the initial prompt failed: {}",
                        session.source.short_label(),
                        cloud::clean_inline(&session.id),
                        cloud::clean_inline(&prompt_err)
                    ),
                );
                return Ok(ExitCode::Error);
            }
            io.show(
                json,
                &json!({ "ok": true, "session": session }),
                format!(
                    "Created {} session {}: {}",
                    session.source.short_label(),
                    cloud::clean_inline(&session.id),
                    cloud::clean_inline(session.display_title())
                ),
            );
        }
        Command::CloudSend { id, message, source } => {
            let text = match message {
                Some(m) => m,
                None => io.read_all(),
            };
            let src = cloud::resolve_source(cloud_client, &id, source);
            cloud_client.send_message(src, &id, &text, true).map_err(cloud::map_cloud_error)?;
            io.show(
                json,
                &json!({ "ok": true, "sessionId": id, "source": src }),
                format!("Sent message to {id}."),
            );
        }
        Command::CloudApprove { id, tool_use_id } => {
            cloud_client
                .send_tool_confirmation(&id, &tool_use_id, true, None)
                .map_err(cloud::map_cloud_error)?;
            io.show(
                json,
                &json!({ "ok": true, "sessionId": id, "toolUseId": tool_use_id, "result": "allow" }),
                format!("Approved tool call {tool_use_id} in {id}."),
            );
        }
        Command::CloudDeny { id, tool_use_id, reason } => {
            cloud_client
                .send_tool_confirmation(&id, &tool_use_id, false, reason.as_deref())
                .map_err(cloud::map_cloud_error)?;
            io.show(
                json,
                &json!({ "ok": true, "sessionId": id, "toolUseId": tool_use_id, "result": "deny" }),
                format!("Denied tool call {tool_use_id} in {id}."),
            );
        }
        Command::CloudInterrupt { id } => {
            cloud_client.interrupt_managed_session(&id).map_err(cloud::map_cloud_error)?;
            io.show(
                json,
                &json!({ "ok": true, "sessionId": id }),
                format!("Interrupted Managed Agent session {id}."),
            );
        }
        Command::CloudArchive { id, source } => {
            let src = cloud::resolve_source(cloud_client, &id, source);
            let archived =
                cloud_client.archive_session(src, &id, true).map_err(cloud::map_cloud_error)?;
            io.show(
                json,
                &json!({ "ok": true, "session": archived }),
                format!("Archived session {}.", archived.id),
            );
        }
        Command::CloudAgents => {
            let agents = cloud_client.list_managed_agents().map_err(cloud::map_cloud_error)?;
            io.show(json, &json!({ "ok": true, "agents": agents }), cloud::format_agents(&agents));
        }
        Command::CloudEnvironments { source } => {
            let mut envs = Vec::new();
            let mut warnings = Vec::new();
            match source {
                Some(src) => {
                    envs = cloud_client
                        .list_environments(src, true)
                        .map_err(cloud::map_cloud_error)?;
                }
                None => {
                    match cloud_client.list_environments(SessionSource::ClaudeCodeCloud, true) {
                        Ok(list) => envs.extend(list),
                        Err(tempest_claude_cloud::Error::NotConfigured(_)) => {}
                        Err(err) => warnings.push(format!("Claude Code Cloud: {err}")),
                    }
                    match cloud_client.list_environments(SessionSource::ManagedAgent, true) {
                        Ok(list) => envs.extend(list),
                        Err(tempest_claude_cloud::Error::NotConfigured(_)) => {}
                        Err(err) => warnings.push(format!("Managed Agents: {err}")),
                    }
                    if envs.is_empty() && !warnings.is_empty() {
                        return Err(ControlError::new(
                            502,
                            "cloud_environments_failed",
                            warnings.join("; "),
                        ));
                    }
                }
            }
            let mut text = cloud::format_environments(&envs);
            for warn in &warnings {
                text.push_str(&format!(
                    "\nWarning: {}",
                    tempest_core::browser::snapshot::strip_terminal_escapes(warn)
                ));
            }
            io.show(json, &json!({ "ok": true, "environments": envs, "warnings": warnings }), text);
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
    run_with_all(args, io, schedule_env, connect, browser, None)
}

/// Run one command with explicit [`ScheduleEnv`], optional [`BrowserClient`],
/// and optional [`CloudClient`] (for tests).
pub fn run_with_all(
    args: &[String],
    io: &mut Io,
    schedule_env: &ScheduleEnv<'_>,
    connect: &mut dyn FnMut() -> Result<Control, ControlError>,
    browser: Option<BrowserClient>,
    cloud_client: Option<CloudClient>,
) -> i32 {
    let browser = browser.unwrap_or_else(|| {
        let on_host = std::env::var(tempest_core::agents::HOST_MACHINE_ENV)
            .ok()
            .is_some_and(|m| !m.trim().is_empty());
        BrowserClient::from_env(&Paths::from_env(), on_host, false)
    });
    let cloud_client = cloud_client.unwrap_or_else(CloudClient::system);
    let (json, outcome) = match args::parse(args) {
        Ok(parsed) => (
            parsed.json,
            execute(
                parsed.command,
                parsed.json,
                io,
                schedule_env,
                connect,
                &browser,
                &cloud_client,
            ),
        ),
        Err(error) => (
            error.json,
            Err(ControlError::new(
                400,
                "invalid_args",
                tempest_core::redact::without_secrets_in_plain_output(&error.message),
            )),
        ),
    };
    match outcome {
        Ok(code) => code as i32,
        Err(error) => {
            if json {
                io.json(&error.to_json());
            } else {
                io.error(&error);
            }
            error.exit_code as i32
        }
    }
}

/// `value` as indented JSON that is safe to print to a terminal. JSON itself
/// escapes control characters only up to U+001F, and some terminals take
/// U+009B for the start of an escape sequence, so U+007F to U+009F are
/// escaped too. They can only be inside strings: whoever reads the JSON gets
/// the same text.
pub fn terminal_json(value: &Value) -> String {
    let json = serde_json::to_string_pretty(value).unwrap_or_else(|_| "null".to_owned());
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        if matches!(c, '\u{7f}'..='\u{9f}') {
            out.push_str(&format!("\\u{:04x}", u32::from(c)));
        } else {
            out.push(c);
        }
    }
    out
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

fn arch_line(text: &str) -> String {
    tempest_core::browser::snapshot::strip_terminal_escapes(&text.replace('\r', "\\r"))
        .replace('\n', "\\n")
}

fn garden_summary(r: &tempest_core::arch::gardener::GardenRunReport) -> String {
    let info = if let Some(page) = &r.review_page {
        format!("Ready for review: {}", page.display())
    } else {
        format!(
            "{}: {}{}{}",
            r.status,
            r.candidate.evidence,
            if r.detail.is_empty() { "" } else { " — " },
            r.detail
        )
    };
    arch_line(&info)
}

fn migrate_legacy_key_before_save<S: tempest_core::secrets::SecretStore>(
    keychain: Result<S, tempest_core::secrets::SecretError>,
    legacy_key: Option<&str>,
) -> std::io::Result<bool> {
    let Some(legacy_key) = legacy_key else {
        return Ok(false);
    };
    let store = keychain.map_err(|err| {
        std::io::Error::other(format!(
            "Failed to open Keychain before saving config (refusing to drop legacy changeReviewLocalOmlx.apiKey): {err}"
        ))
    })?;
    let wrote = tempest_core::secrets::migrate_legacy_omlx_api_key(&store, Some(legacy_key))
        .map_err(|err| {
            // Redact the legacy key if a secret-store helper echoed it in stderr (F3).
            let mut detail = err.to_string();
            let trimmed = legacy_key.trim();
            if !trimmed.is_empty() {
                detail = detail.replace(trimmed, "[REDACTED]");
            }
            if !legacy_key.is_empty() && legacy_key != trimmed {
                detail = detail.replace(legacy_key, "[REDACTED]");
            }
            std::io::Error::other(format!(
                "Failed to migrate legacy changeReviewLocalOmlx.apiKey into Keychain (refusing to drop it from config.json): {detail}"
            ))
        })?;
    Ok(wrote)
}

fn try_migrate_legacy_key_on_read<S: tempest_core::secrets::SecretStore>(
    paths: &tempest_core::config::Paths,
    keychain: Result<S, tempest_core::secrets::SecretError>,
) -> tempest_core::config::AppConfig {
    let config = tempest_core::config::AppConfig::load(paths);
    if config.legacy_change_review_local_omlx_api_key.is_none() || !paths.config_file().is_file() {
        return config;
    }
    let Ok(store) = keychain else {
        return config;
    };
    // Single-pass two-phase CAS: perform Keychain migration outside
    // `config.json.lock` so an unanswered unlock prompt never blocks unrelated
    // writers (F10), then clear `apiKey` under lock only if it still matches
    // the exact migrated value (never erasing a concurrent replacement key, F7).
    let snapshot = tempest_core::config::AppConfig::load(paths);
    let Some(candidate_key) = snapshot.legacy_change_review_local_omlx_api_key.clone() else {
        return snapshot;
    };
    let Ok(wrote_new_entry) =
        tempest_core::secrets::migrate_legacy_omlx_api_key(&store, Some(&candidate_key))
    else {
        return snapshot;
    };
    let cas = tempest_core::config::AppConfig::update_locked(paths, |fresh| {
        if fresh.legacy_change_review_local_omlx_api_key.as_deref() == Some(candidate_key.as_str())
        {
            fresh.clear_legacy_change_review_local_omlx_api_key();
            Ok::<_, std::io::Error>((true, true))
        } else {
            Ok::<_, std::io::Error>((false, false))
        }
    });
    match cas {
        Ok((updated, true)) => updated,
        Ok((fresh, false)) => {
            if wrote_new_entry && fresh.legacy_change_review_local_omlx_api_key.is_some() {
                // Roll back our stale write ONLY if Keychain still holds
                // `candidate_key` so the replacement key on disk migrates cleanly (F3/F7).
                tempest_core::secrets::rollback_legacy_omlx_api_key(&store, &candidate_key);
            }
            fresh
        }
        Err(_) => snapshot,
    }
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

    #[test]
    fn json_output_has_no_raw_control_characters() {
        let text: String = ('\0'..='\u{a0}').chain("\\ é 日本 🎉".chars()).collect();
        let value = json!({ "text": text, "key\u{9b}31m": [text] });
        let mut out = Vec::new();
        let mut io = Io { out: &mut out, err: &mut Vec::new(), stdin: &mut &b""[..] };
        io.json(&value);
        let printed = String::from_utf8(out).unwrap();
        assert!(!printed.contains(|c: char| c.is_control() && c != '\n'), "{printed:?}");
        assert!(printed.contains(r"\u007f\u0080") && printed.contains(r"\u009b"), "{printed}");
        assert!(printed.contains("\u{a0}") && printed.contains("é 日本 🎉"), "{printed}");
        assert_eq!(serde_json::from_str::<Value>(&printed).unwrap(), value);
    }

    /// A repository whose branch changes one line, a scratch data folder
    /// whose settings name a stand-in `claude` that reports `findings`,
    fn copy_dir_all(src: &std::path::Path, dst: &std::path::Path) {
        std::fs::create_dir_all(dst).unwrap();
        for entry in std::fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            let kind = match entry.file_type() {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                kind => kind.unwrap(),
            };
            let target = dst.join(entry.file_name());
            if kind.is_symlink() {
                if let Ok(link) = std::fs::read_link(entry.path()) {
                    #[cfg(unix)]
                    let _ = std::os::unix::fs::symlink(link, &target);
                }
            } else if kind.is_dir() {
                copy_dir_all(&entry.path(), &target);
            } else {
                match std::fs::copy(entry.path(), target) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    copied => {
                        copied.unwrap();
                    }
                }
            }
        }
    }

    fn review_scratch_template() -> &'static std::path::Path {
        static TEMPLATE: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
        TEMPLATE
            .get_or_init(|| {
                let dir = tempfile::tempdir().unwrap();
                let repo = dir.path();
                std::fs::write(repo.join("a.txt"), "one\nlet count = two;\nthree\n").unwrap();
                let ok = std::process::Command::new("sh")
                    .args([
                        "-c",
                        "git init -q -b main && git config gc.auto 0 && git config maintenance.auto false && git config core.fsmonitor false && git config core.excludesFile /dev/null && git add -A && git commit -q -m base && git checkout -q -b work",
                    ])
                    .current_dir(repo)
                    .env_remove("GIT_CONFIG")
                    .env_remove("GIT_CONFIG_PARAMETERS")
                    .envs([
                        ("GIT_CONFIG_GLOBAL", "/dev/null"),
                        ("GIT_CONFIG_NOSYSTEM", "1"),
                        ("GIT_CONFIG_COUNT", "0"),
                        ("GIT_AUTHOR_NAME", "t"),
                        ("GIT_AUTHOR_EMAIL", "t@example.com"),
                        ("GIT_COMMITTER_NAME", "t"),
                        ("GIT_COMMITTER_EMAIL", "t@example.com"),
                    ])
                    .status()
                    .unwrap()
                    .success();
                assert!(ok, "init review scratch template");
                std::fs::write(repo.join("a.txt"), "one\nlet count = 2;\nthree\n").unwrap();
                dir
            })
            .path()
    }

    /// and what `tempest <line>` printed there.
    fn review_in_scratch(findings: Value, line: &str) -> (i32, String, String) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        copy_dir_all(review_scratch_template(), &repo);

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

    #[test]
    fn arch_commands_check_freeze_tighten_and_move_without_daemon() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("project");
        std::fs::create_dir_all(repo.join(".tempest")).unwrap();
        std::fs::create_dir_all(repo.join("nested")).unwrap();
        std::fs::write(repo.join(".tempest/architecture.toml"),"version=1\n[[modules]]\nname='a'\npaths=['a.ts']\n[[modules]]\nname='b'\npaths=['b.ts']").unwrap();
        std::fs::write(repo.join("a.ts"), "import './b';").unwrap();
        std::fs::write(repo.join("b.ts"), "export const b=1;").unwrap();
        let paths = Paths::new(tmp.path().join("data"));
        let scheduler = default_scheduler();
        let cwd = repo.join("nested");
        let env = ScheduleEnv {
            paths: &paths,
            backend: scheduler.as_ref(),
            tempest_binary: None,
            hc_session_override: None,
            connect_session: None,
            notifier: &SystemFailureNotifier,
            on_host: false,
            cwd: cwd.to_str().unwrap(),
        };
        let run = |line: &str| {
            let args = line.split_whitespace().map(str::to_owned).collect::<Vec<_>>();
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let mut io = Io { out: &mut out, err: &mut err, stdin: &mut &b""[..] };
            let code = run_with_schedule(&args, &mut io, &env, &mut || {
                panic!("arch connected to the daemon")
            });
            let value: Value = serde_json::from_slice(&out).unwrap();
            (code, value)
        };
        let (code, report) = run("arch check --json");
        assert_eq!(code, 1);
        assert_eq!(report["violations"][0]["edge"]["from_file"], "a.ts");
        assert_eq!(run("arch ratchet --worktree .. --freeze --json").0, 0);
        assert_eq!(run("arch check --require-tight --json").0, 0);
        assert_eq!(run("arch move b.ts lib/b.ts --dry-run --json").0, 0);
        assert!(repo.join("b.ts").exists());
        assert_eq!(run("arch move b.ts lib/b.ts --json").0, 0);
        assert_eq!(run("arch check --require-tight --json").0, 1);
        assert_eq!(run("arch ratchet --tighten --json").0, 0);
        assert_eq!(run("arch check --require-tight --json").0, 0);
        assert_ne!(run("arch ratchet --freeze --tighten --json").0, 0);
    }

    #[test]
    fn architecture_summary_fields_cannot_start_a_spoofed_line() {
        for field in
            ["init diagram", "refinement fallback", "remediation", "filename", "gate reason"]
        {
            let text = arch_line(&format!("{field}\u{1b}[31m\r\nForged success"));
            assert!(!text.contains(['\r', '\n', '\u{1b}']));
            assert!(text.ends_with(r"\r\nForged success"));
        }
    }

    #[test]
    fn garden_prints_non_survivor_status_reason_and_sanitizes_paths() {
        let mut report: tempest_core::arch::gardener::GardenRunReport=serde_json::from_value(json!({
          "run_id":"run", "base":"base", "status":"discarded", "detail":"Gate 2: \u{1b}[31mstill present",
          "candidate":{"candidate_id":"a","signal_kind":"DeleteDead","files":["a.ts"],"files_hash":"abc","subject":"a.ts","evidence":"dead file","recent_commits":2,"caller_fanout":0,"score":1,"reference_checklist":[]},
          "steps":[],"reviews":[],"asks":[]
        })).unwrap();
        for status in ["discarded", "SkipIntentional", "DeferredContractOrSize", "triage_invalid"] {
            report.status = status.into();
            let line = garden_summary(&report);
            assert!(
                line.contains(status)
                    && line.contains("Gate 2: still present")
                    && !line.contains('\u{1b}')
            );
        }
        report.review_page = Some("unsafe\u{1b}[31mfolder/review.html".into());
        assert_eq!(garden_summary(&report), "Ready for review: unsafefolder/review.html");
    }

    #[test]
    fn architecture_terminal_output_sanitizes_policy_and_move_paths() {
        let t = tempfile::tempdir().unwrap();
        let r = t.path().join("repo");
        std::fs::create_dir_all(r.join(".tempest")).unwrap();
        std::fs::write(r.join(".tempest/architecture.toml"),"version=1\n[[modules]]\nname='a'\npaths=['a.ts']\nremediation=\"use \\u001B[31mbarrel\"\n[[modules]]\nname='b'\npaths=['b.ts']").unwrap();
        std::fs::write(r.join("a.ts"), "import './b';").unwrap();
        std::fs::write(r.join("b.ts"), "export {};").unwrap();
        let paths = Paths::new(t.path().join("state"));
        let scheduler = default_scheduler();
        let env = ScheduleEnv {
            paths: &paths,
            backend: scheduler.as_ref(),
            tempest_binary: None,
            hc_session_override: None,
            connect_session: None,
            notifier: &SystemFailureNotifier,
            on_host: false,
            cwd: r.to_str().unwrap(),
        };
        let run = |args: &[&str]| {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let mut io = Io { out: &mut out, err: &mut err, stdin: &mut &b""[..] };
            run_with_schedule(
                &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                &mut io,
                &env,
                &mut || panic!("unexpected daemon"),
            );
            out.extend(err);
            String::from_utf8(out).unwrap()
        };
        let check = run(&["arch", "check"]);
        assert!(check.contains("use barrel"), "{check}");
        assert!(!check.contains('\u{1b}'));
        let odd = "t\u{1b}[31mint.ts";
        let moved = run(&["arch", "move", "b.ts", odd, "--dry-run"]);
        assert!(moved.contains("tint.ts") && !moved.contains('\u{1b}'), "{moved}");
        for verb in ["apply", "dismiss"] {
            let err = run(&["arch", verb, odd]);
            assert!(!err.contains('\u{1b}'), "{err}");
        }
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
            out.contains("nothing written says the behaviour is meant. Fix what each describes and no more.\n  F1 [major] a.txt:2 — Digit where a word was")
                && out.contains("Fix (1): "),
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
            (&value["ok"], &value["fix"], &value["ask"]),
            (&json!(true), &json!(1), &json!(0))
        );
        assert_eq!(value["withheld"], json!({ "style": 2 }));
        assert_eq!(value["review"]["findings"].as_array().unwrap().len(), 1);
        assert_eq!(value["review"]["findings"][0]["tier"], "fix");
    }

    #[test]
    fn findings_cut_for_length_are_counted_and_listed_on_request() {
        // The stand-in checks nothing. Of the seven findings left unchecked,
        // six are one reviewer's word, and five of those are listed.
        let many: Vec<Value> =
            (0..4).map(|n| review_finding(&format!("Defect {n}"), "wrong_result")).collect();
        let (_, out, _) = review_in_scratch(json!(many), "review --agent claude");
        // One pair (the stand-in pairs the first of each), then 3 + 3 alone.
        assert!(
            out.contains("Fix (6): ") && out.contains("Not checked: one reviewer only."),
            "{out}"
        );
        assert!(out.contains("Note: 6 findings under Fix were not checked"), "{out}");
        assert!(out.contains("Not shown: 1 not confirmed. `tempest review show"), "{out}");
        let (_, out, _) = review_in_scratch(json!(many), "review --agent claude --all");
        assert!(out.contains("past the first 5 such"), "{out}");
    }

    #[test]
    fn review_says_when_there_is_nothing_to_fix_or_nothing_to_review() {
        let (code, out, _) = review_in_scratch(json!([]), "review --agent claude");
        assert_eq!(code, 0);
        assert!(out.contains("No findings. Nothing here needs fixing"), "{out}");

        let (code, _, err) = review_in_scratch(json!([]), "review --agent claude --base nope");
        assert_eq!(code, 1);
        assert!(err.contains("no branch or commit named nope"), "{err}");

        // On an SSH host it is run there, in the same way.
        let (code, out, err) = review_in_scratch(json!([]), "host review --agent claude");
        assert_eq!((code, err.as_str()), (0, ""));
        assert!(out.contains("No findings. Nothing here needs fixing"), "{out}");

        // A folder on another machine is not taken for one here.
        for line in ["review --worktree ssh://box/w", "host review --worktree ssh://other/w"] {
            let (code, _, err) = review_in_scratch(json!([]), line);
            assert_eq!(code, 1);
            assert!(err.contains("the machine its worktree is on"), "{err}");
        }

        let (code, _, err) = review_in_scratch(json!([]), "review show cr-none");
        assert_eq!(code, 1);
        assert!(err.contains("There is no review cr-none"), "{err}");
    }

    #[test]
    fn review_stats_cli_reports_status_exports_redacted_and_clears() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let mut config = tempest_core::config::AppConfig::default();
        config.set_review_telemetry_enabled(true);
        config.save(&paths).unwrap();

        tempest_core::review_stats::append_telemetry(
            &paths,
            &tempest_core::review_stats::ReviewTelemetryEvent::PrOpened {
                pr: "SecretOrg/private-repo#12".into(),
                head_oid: "cafebabe".into(),
                file_count: 3,
                logic_lines: 40,
                total_lines: 100,
                mechanical_files: 1,
                pure_move_files: 0,
                diff_load_ms: Some(250),
                cached_guide_hit: Some(false),
                ts_ms: 1000,
            },
        )
        .unwrap();

        let backend = default_scheduler();
        let env = ScheduleEnv {
            paths: &paths,
            backend: backend.as_ref(),
            tempest_binary: None,
            hc_session_override: None,
            connect_session: None,
            notifier: &SystemFailureNotifier,
            on_host: false,
            cwd: "/",
        };
        let run_cli = |line: &str| {
            let args: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let mut input: &[u8] = &[];
            let mut io = Io { out: &mut out, err: &mut err, stdin: &mut input };
            let mut connect = || Err(ControlError::not_running());
            let code = run_with_schedule(&args, &mut io, &env, &mut connect);
            (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
        };

        let (code, out, err) = run_cli("review stats status --json");
        assert_eq!((code, err.as_str()), (0, ""));
        let val: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(val["status"]["enabled"], json!(true));
        assert_eq!(val["status"]["eventCount"], json!(1));
        assert_eq!(val["status"]["prReviewEvents"], json!(1));

        let (code, out, err) = run_cli("review stats");
        assert_eq!((code, err.as_str()), (0, ""));
        assert!(out.contains("# Tempest Review Statistics Debrief"), "{out}");
        assert!(!out.contains("SecretOrg"), "{out}");

        let target = dir.path().join("bundle.json");
        let (code, out, err) = run_cli(&format!("review stats export {} --json", target.display()));
        assert_eq!((code, err.as_str()), (0, ""));
        let exported: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(exported["export"]["redacted"], json!(true));
        let json_text = std::fs::read_to_string(&target).unwrap();
        let md_text = std::fs::read_to_string(target.with_extension("md")).unwrap();
        assert!(!json_text.contains("SecretOrg"), "{json_text}");
        assert!(!md_text.contains("SecretOrg"), "{md_text}");

        let (code, out, err) = run_cli("review stats clear --json");
        assert_eq!((code, err.as_str()), (0, ""));
        let cleared: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(cleared["cleared"], json!(true));
        assert!(!paths.review_telemetry_file().exists());
    }

    #[test]
    fn review_second_opinion_cli_reports_status_summary_and_clears() {
        let dir = tempfile::tempdir().unwrap();
        let paths = tempest_core::config::Paths::new(dir.path());
        let mut config = tempest_core::config::AppConfig::default();
        config.set_change_review_second_opinion_enabled(true);
        config.save(&paths).unwrap();

        let review_event = change_review::second_opinion::SecondOpinionEvent::Review(
            change_review::second_opinion::SecondOpinionReviewRecord {
                schema_version: change_review::second_opinion::SCHEMA_VERSION,
                review_id: "cr-1".to_owned(),
                ts_ms: 1_000,
                agent: "codex".to_owned(),
                model: change_review::second_opinion::SECOND_OPINION_MODEL.to_owned(),
                effort: change_review::second_opinion::SECOND_OPINION_EFFORT.to_owned(),
                eligible_count: 1,
                batches_attempted: 1,
                batches_failed: 0,
                elapsed_ms: 420,
                status: change_review::second_opinion::ReviewOutcome::Completed,
                failure_kind: None,
                candidates: vec![change_review::second_opinion::CandidateRecord {
                    finding_id: "F2".to_owned(),
                    status: change_review::second_opinion::CandidateStatus::Answered,
                    holds: Some(change_review::second_opinion::HoldsVerdict::Yes),
                    cause: Some(change_review::second_opinion::CauseVerdict::NewPath),
                    intent: Some(change_review::second_opinion::IntentVerdict::None),
                    raw_tier: Some(change_review::second_opinion::RawTier::Ask),
                    proposed_action: Some(change_review::second_opinion::ProposedAction::WouldAsk),
                    failure_kind: None,
                    elapsed_ms: 420,
                }],
            },
        );
        let empty_event = change_review::second_opinion::SecondOpinionEvent::Review(
            change_review::second_opinion::SecondOpinionReviewRecord {
                schema_version: change_review::second_opinion::SCHEMA_VERSION,
                review_id: "cr-2".to_owned(),
                ts_ms: 2_000,
                agent: "codex".to_owned(),
                model: change_review::second_opinion::SECOND_OPINION_MODEL.to_owned(),
                effort: change_review::second_opinion::SECOND_OPINION_EFFORT.to_owned(),
                eligible_count: 0,
                batches_attempted: 0,
                batches_failed: 0,
                elapsed_ms: 0,
                status: change_review::second_opinion::ReviewOutcome::Empty,
                failure_kind: None,
                candidates: Vec::new(),
            },
        );
        let owner_event = change_review::second_opinion::SecondOpinionEvent::OwnerDecision(
            change_review::second_opinion::SecondOpinionOwnerDecisionRecord {
                schema_version: change_review::second_opinion::SCHEMA_VERSION,
                review_id: "cr-1".to_owned(),
                finding_id: "F2".to_owned(),
                action: change_review::second_opinion::OwnerAction::Ticket,
                ts_ms: 3_000,
            },
        );
        let log_path = paths.change_review_second_opinion_file();
        change_review::second_opinion::append_event_to(&log_path, &review_event).unwrap();
        change_review::second_opinion::append_event_to(&log_path, &empty_event).unwrap();
        change_review::second_opinion::append_event_to(&log_path, &owner_event).unwrap();

        let backend = default_scheduler();
        let env = ScheduleEnv {
            paths: &paths,
            backend: backend.as_ref(),
            tempest_binary: None,
            hc_session_override: None,
            connect_session: None,
            notifier: &SystemFailureNotifier,
            on_host: false,
            cwd: "/",
        };
        let run_cli = |line: &str| {
            let args: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let mut input: &[u8] = &[];
            let mut io = Io { out: &mut out, err: &mut err, stdin: &mut input };
            let mut connect = || Err(ControlError::not_running());
            let code = run_with_schedule(&args, &mut io, &env, &mut connect);
            (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
        };

        let (code, out, err) = run_cli("review second-opinion status --json");
        assert_eq!((code, err.as_str()), (0, ""));
        let val: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(val["status"]["enabled"], json!(true));
        assert_eq!(val["status"]["model"], json!("gpt-6.1-terra"));
        assert_eq!(val["status"]["effort"], json!("medium"));
        assert_eq!(val["status"]["reviewRecords"], json!(2));
        assert_eq!(val["status"]["ownerDecisionRecords"], json!(1));

        let (code, out, err) = run_cli("review second-opinion --json");
        assert_eq!((code, err.as_str()), (0, ""));
        let val: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(val["summary"]["reviewsTotal"], json!(2));
        assert_eq!(val["summary"]["emptyReviews"], json!(1));
        assert_eq!(val["summary"]["wouldAskTotal"], json!(1));
        assert_eq!(val["summary"]["ownerDecisionsMatched"], json!(1));

        let (code, out, err) = run_cli("review second-opinion");
        assert_eq!((code, err.as_str()), (0, ""));
        assert!(out.contains("gpt-6.1-terra (effort: medium)"), "{out}");
        assert!(out.contains("1 empty"), "{out}");
        assert!(out.contains("1 would ask"), "{out}");

        let (code, out, err) = run_cli("review second-opinion clear --json");
        assert_eq!((code, err.as_str()), (0, ""));
        let cleared: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(cleared["cleared"], json!(true));
        assert!(!paths.change_review_second_opinion_file().exists());
    }

    #[test]
    fn review_backend_cli_toggles_persists_and_rejects_non_loopback_endpoints() {
        let dir = tempfile::tempdir().unwrap();
        let paths = tempest_core::config::Paths::new(dir.path());
        let backend = default_scheduler();
        let env = ScheduleEnv {
            paths: &paths,
            backend: backend.as_ref(),
            tempest_binary: None,
            hc_session_override: None,
            connect_session: None,
            notifier: &SystemFailureNotifier,
            on_host: false,
            cwd: "/",
        };
        let run_cli = |line: &str| {
            let args: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let mut input: &[u8] = &[];
            let mut io = Io { out: &mut out, err: &mut err, stdin: &mut input };
            let mut connect = || Err(ControlError::not_running());
            let code = run_with_schedule(&args, &mut io, &env, &mut connect);
            (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
        };

        // Defaults to Paid.
        let (code, out, err) = run_cli("review backend --json");
        assert_eq!((code, err.as_str()), (0, ""));
        let val: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(val["backend"], json!("paid"));
        assert_eq!(
            val["localOmlx"]["endpoint"],
            json!(tempest_core::config::DEFAULT_CHANGE_REVIEW_OMLX_ENDPOINT)
        );
        assert_eq!(
            val["localOmlx"]["model"],
            json!(tempest_core::config::DEFAULT_CHANGE_REVIEW_OMLX_MODEL)
        );

        // Switch to Local oMLX with custom loopback endpoint and model.
        let (code, out, err) = run_cli(
            "review backend local-omlx --endpoint http://127.0.0.1:9090 --model Qwen4-35B-A3B-8bit --json",
        );
        assert_eq!((code, err.as_str()), (0, ""));
        let val: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(val["backend"], json!("localOmlx"));
        assert_eq!(val["updated"], json!(true));
        let persisted = tempest_core::config::AppConfig::load(&paths);
        assert_eq!(
            persisted.change_review_backend(),
            tempest_core::config::ChangeReviewBackend::LocalOmlx
        );
        assert_eq!(persisted.change_review_local_omlx_endpoint(), "http://127.0.0.1:9090");
        assert_eq!(persisted.change_review_local_omlx_model(), "Qwen4-35B-A3B-8bit");

        // Non-loopback endpoints and credentialed URLs are rejected without echoing secrets.
        let (code, _, _) = run_cli("review backend --endpoint https://evil.example:8989");
        assert_ne!(code, 0);
        let (code, out, err) =
            run_cli("review backend --endpoint http://alice:secret-pass-42@127.0.0.1:8989");
        assert_ne!(code, 0);
        assert!(!out.contains("secret-pass-42") && !err.contains("secret-pass-42"), "{err}");
        assert!(!out.contains("alice") && !err.contains("alice"), "{err}");

        // Switch back to Paid and reset endpoint/model overrides.
        let (code, out, err) = run_cli("review backend paid --clear-endpoint --clear-model --json");
        assert_eq!((code, err.as_str()), (0, ""));
        let val: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(val["backend"], json!("paid"));
        let reverted = tempest_core::config::AppConfig::load(&paths);
        assert_eq!(
            reverted.change_review_backend(),
            tempest_core::config::ChangeReviewBackend::Paid
        );
        assert_eq!(
            reverted.change_review_local_omlx_endpoint(),
            tempest_core::config::DEFAULT_CHANGE_REVIEW_OMLX_ENDPOINT
        );

        // F1/F3: if Keychain cannot be opened or refuses the write, the CLI
        // update aborts before saving config.json so the legacy apiKey is preserved.
        std::fs::write(
            paths.config_file(),
            serde_json::to_string_pretty(&json!({
                "changeReviewBackend": "localOmlx",
                "changeReviewLocalOmlx": {
                    "endpoint": "http://127.0.0.1:8989",
                    "model": "Q1",
                    "apiKey": "only-credential-do-not-drop"
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let failed_open: Result<_, _> =
            tempest_core::config::AppConfig::update_locked(&paths, |cfg| {
                migrate_legacy_key_before_save::<tempest_core::secrets::MacKeychain>(
                    Err(tempest_core::secrets::SecretError::Unsupported),
                    cfg.legacy_change_review_local_omlx_api_key.as_deref(),
                )?;
                Ok::<_, std::io::Error>((true, ()))
            });
        assert!(failed_open.is_err());
        let still_on_disk = std::fs::read_to_string(paths.config_file()).unwrap();
        assert!(still_on_disk.contains("only-credential-do-not-drop"));

        // F3: a secret-store error that echoes the legacy credential is redacted.
        struct EchoingFailStore;
        impl tempest_core::secrets::SecretStore for EchoingFailStore {
            fn set(
                &self,
                name: &str,
                value: &str,
            ) -> Result<(), tempest_core::secrets::SecretError> {
                Err(tempest_core::secrets::SecretError::Keychain {
                    action: "save",
                    name: name.to_owned(),
                    detail: format!("store rejected value {value}"),
                })
            }
            fn get(
                &self,
                _name: &str,
            ) -> Result<Option<String>, tempest_core::secrets::SecretError> {
                Ok(None)
            }
            fn delete(&self, _name: &str) -> Result<(), tempest_core::secrets::SecretError> {
                Ok(())
            }
        }
        let echoed_err = migrate_legacy_key_before_save(
            Ok(EchoingFailStore),
            Some("local-demo-key-do-not-echo"),
        )
        .unwrap_err()
        .to_string();
        assert!(!echoed_err.contains("local-demo-key-do-not-echo"), "{echoed_err}");
        assert!(echoed_err.contains("[REDACTED]"), "{echoed_err}");

        // F11: read-only CLI query helper migrates legacy apiKey into a
        // persistent store and scrubs config.json, while leaving config.json
        // untouched if Keychain is unavailable.
        struct MemStore(std::sync::Mutex<Option<String>>);
        impl tempest_core::secrets::SecretStore for MemStore {
            fn set(
                &self,
                name: &str,
                value: &str,
            ) -> Result<(), tempest_core::secrets::SecretError> {
                if name == "OMLX_API_KEY" {
                    *self.0.lock().unwrap() = Some(value.to_owned());
                }
                Ok(())
            }
            fn get(
                &self,
                name: &str,
            ) -> Result<Option<String>, tempest_core::secrets::SecretError> {
                Ok(if name == "OMLX_API_KEY" { self.0.lock().unwrap().clone() } else { None })
            }
            fn delete(&self, _name: &str) -> Result<(), tempest_core::secrets::SecretError> {
                *self.0.lock().unwrap() = None;
                Ok(())
            }
        }
        let store = MemStore(std::sync::Mutex::new(None));
        let cfg_after_read = try_migrate_legacy_key_on_read(&paths, Ok(store));
        assert_eq!(cfg_after_read.legacy_change_review_local_omlx_api_key, None);
        let scrubbed = std::fs::read_to_string(paths.config_file()).unwrap();
        assert!(!scrubbed.contains("only-credential-do-not-drop") && !scrubbed.contains("apiKey"));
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
