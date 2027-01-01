//! Scheduled Work management and execution (`tempest schedule ...`).
//!
//! Management commands (`list`, `add`, `edit`, `remove`, `enable`, `disable`,
//! `history`) operate directly on `schedules.json`, `schedules/history.jsonl`,
//! and the platform scheduler (`launchd` on macOS) without requiring Tempest
//! or herdr-core to be running. Every mutation runs inside a single locked
//! [`ScheduleStore::transact`] so concurrent edits, pauses, and deletes never
//! clobber each other or drift out of sync with `launchd`.
//!
//! `run` acquires the per-schedule overlap lock, handles wake catch-up against
//! durable per-schedule state, reserves concurrency capacity under a short-lived
//! gate lock (never held across slow worktree creation or prepare scripts),
//! launches the agent through [`Control::launch`] (same path as
//! `tempest agent launch`), and publishes the outcome atomically to
//! `schedules/history.jsonl`.

use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use serde::Serialize;
use serde_json::Map;
use tempest_core::agents::{PermissionMode, bypass_not_ruled_out};
use tempest_core::config::{AppConfig, PathResolver, Paths};
use tempest_core::hosts;
use tempest_core::redact::{
    CollectedSecrets, without_secrets_in_output_fields_with_extra,
    without_secrets_in_output_with_extra, without_secrets_in_plain_output,
    without_secrets_in_plain_path,
};
use tempest_core::schedule::{
    ActiveRunLedger, CatchUpDecision, ConcurrencyGateLock, HistoryStore, LocalDateTime, RunOutcome,
    RunRecord, RunTrigger, Schedule, ScheduleCadence, ScheduleLock, ScheduleStore, ScheduleTarget,
    ScheduledAgent, SchedulerBackend, SlotReservation, build_job_spec, concurrency_cap_reached,
    count_unique_active_runs, decide_catch_up, expand_worktree_pattern, new_schedule_id,
    resolve_tempest_binary, terminal_counts_as_active, validate_schedule, validate_schedule_id,
};
use tempest_core::worktree::WorktreeManager;
use tempest_hc::labels;

use crate::resolve;
use crate::service::Control;
use crate::time::{iso8601, now_ms};
use crate::types::{
    ActivityCapabilities, AgentKind, ControlError, LaunchAgentParams, LaunchAgentResult,
};

/// How long `tempest schedule run` waits for the short-lived concurrency gate
/// lock when multiple schedules fire at the exact same minute.
const CONCURRENCY_GATE_WAIT: Duration = Duration::from_secs(10);

/// Posts a user-visible notification when a scheduled run fails (e.g.,
/// herdr-core is not installed or unreachable).
pub trait FailureNotifier: Send + Sync {
    fn notify(&self, title: &str, body: &str);
}

/// Best-effort macOS notification via `osascript` (skipped if
/// `TEMPEST_NO_NOTIFY=1` or on non-macOS).
pub struct SystemFailureNotifier;

impl FailureNotifier for SystemFailureNotifier {
    fn notify(&self, title: &str, body: &str) {
        if std::env::var("TEMPEST_NO_NOTIFY").ok().as_deref() == Some("1") {
            return;
        }
        #[cfg(target_os = "macos")]
        {
            let script = format!(
                "display notification \"{}\" with title \"{}\"",
                applescript_escape(body),
                applescript_escape(title)
            );
            let _ = std::process::Command::new("/usr/bin/osascript")
                .args(["-e", &script])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
        #[cfg(not(target_os = "macos"))]
        {
            // The desktop's notification service, if `notify-send` is there.
            let _ = std::process::Command::new("notify-send")
                .args(["--app-name=Tempest", "--", title, body])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
}

/// Silent notifier for tests.
pub struct NoopNotifier;

impl FailureNotifier for NoopNotifier {
    fn notify(&self, _title: &str, _body: &str) {}
}

#[cfg(any(target_os = "macos", test))]
fn applescript_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\r' | '\n' => out.push(' '),
            c if c.is_control() => {}
            other => out.push(other),
        }
    }
    out
}

/// Connects to a specific `herdr-core` session by optional name (`None` = the
/// channel/config-dir default session). When `start_if_stopped` is `false`,
/// returns `Ok(None)` if that peer session is not currently running instead of
/// spawning a new server.
pub type SessionConnector<'a> =
    &'a dyn Fn(Option<&str>, bool) -> Result<Option<Control>, ControlError>;

/// Runtime environment for schedule commands.
pub struct ScheduleEnv<'a> {
    pub paths: &'a Paths,
    pub backend: &'a dyn SchedulerBackend,
    /// Path to `tempest` embedded in LaunchAgent plists. Resolved via
    /// [`resolve_tempest_binary`] when `None`.
    pub tempest_binary: Option<&'a Path>,
    /// Explicit `TEMPEST_HC_SESSION` to pass through the plist, if overridden.
    pub hc_session_override: Option<&'a str>,
    /// Optional session-aware `herdr-core` connector so `tempest schedule run`
    /// honors each schedule's persisted `hc_session_override` (even when
    /// invoked manually from a different caller session) and enforces the
    /// store-wide concurrency cap across peer cores sharing this store.
    pub connect_session: Option<SessionConnector<'a>>,
    pub notifier: &'a dyn FailureNotifier,
    /// True when running inside an SSH host terminal (`TEMPEST_HOST_MACHINE`).
    pub on_host: bool,
    pub cwd: &'a str,
}

/// Resolve the authoritative `herdr-core` session identity for `schedule`
/// inside `paths`, independent of any caller `TEMPEST_HC_SESSION` environment
/// variable: explicit `schedule.hc_session_override` if set, otherwise the
/// store's deterministic default session derived from `paths.root()` & channel.
pub fn resolved_session_for_schedule(paths: &Paths, schedule: &Schedule) -> String {
    schedule
        .hc_session_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| tempest_hc::session_name_for_config_dir(paths.root()))
}

fn connect_peer_session_default(
    paths: &Paths,
    session_override: Option<&str>,
) -> Result<Option<Control>, ControlError> {
    let session = session_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| tempest_hc::session_name_for_config_dir(paths.root()));
    let socket = tempest_hc::socket_path(&session);
    if !socket.exists() {
        return Ok(None);
    }
    let client = tempest_hc::HcClient::connect_socket(&socket).map_err(|err| {
        ControlError::new(
            503,
            "tempest_not_running",
            format!("Could not reach peer herdr-core session '{session}': {err}"),
        )
    })?;
    Ok(Some(Control::new(client, paths.clone(), crate::service::Caller::default())))
}

impl ScheduleEnv<'_> {
    fn ensure_local(&self, action: &str) -> Result<(), ControlError> {
        if self.on_host {
            return Err(ControlError::new(
                400,
                "unsupported_on_host",
                format!(
                    "Scheduled Work ({action}) is not supported on SSH hosts: schedules run locally on your Mac via launchd."
                ),
            ));
        }
        Ok(())
    }

    /// Whether the agent that asks was started with `refuse_bypass`. launchd
    /// runs what is saved here with no agent to ask about, so it is asked
    /// now, of the core this store belongs to as well as the one named: the
    /// caller may have named another.
    fn caller_refuses_bypass(&self) -> Result<bool, ControlError> {
        let Some(connect) = self.connect_session else {
            return Ok(false);
        };
        let own = tempest_hc::session_name_for_config_dir(self.paths.root());
        let named = self.hc_session_override.filter(|named| *named != own);
        for session in [Some(own.as_str()), named].into_iter().flatten() {
            let asked = match connect(Some(session), false) {
                Ok(Some(control)) => control.caller_refuses_bypass(),
                // No core there, so no agent in it.
                Ok(None) => Ok(false),
                Err(error) => Err(error),
            };
            match asked {
                Ok(false) => {}
                Ok(true) => return Ok(true),
                // Schedules can be managed with herdr-core down, but not by
                // an agent that cannot be asked about.
                Err(error) if in_agent_terminal() => return Err(error),
                Err(_) => {}
            }
        }
        Ok(false)
    }

    fn sync_backend(&self, schedule: &Schedule) -> Result<(), ControlError> {
        if !schedule.enabled {
            self.backend
                .uninstall(&schedule.id)
                .map_err(|err| ControlError::new(500, "scheduler_error", err))?;
            return Ok(());
        }
        let binary = match self.tempest_binary {
            Some(path) => path.to_path_buf(),
            None => resolve_tempest_binary()
                .map_err(|err| ControlError::new(500, "tempest_binary_not_found", err))?,
        };
        let spec = build_job_spec(
            self.backend,
            &schedule.id,
            &binary,
            self.paths,
            schedule.cadence.to_launchd_intervals(),
            schedule.hc_session_override.as_deref(),
        );
        self.backend.install(&spec).map_err(|err| ControlError::new(500, "scheduler_error", err))
    }
}

fn in_agent_terminal() -> bool {
    std::env::var("TEMPEST_AGENT_ID").is_ok_and(|id| !id.trim().is_empty())
}

/// Why `schedule` cannot be run with its permission checks kept, as far as it
/// and Tempest's settings tell. The agent's own are looked at when it starts.
fn without_checks(schedule: &Schedule, config: &AppConfig) -> Option<String> {
    if schedule.permission_mode == PermissionMode::Bypass {
        return Some("This schedule is set to bypass all permissions".to_owned());
    }
    bypass_not_ruled_out(AgentKind::from(schedule.agent).as_str(), config)
}

/// `lasting`: the schedule itself is held to its checks, whoever runs it, and
/// the user may hear of this long after an agent made it so.
fn bypass_refused(why: &str, lasting: bool) -> ControlError {
    let lift = match lasting {
        true => " Only the user can lift that, by setting it to bypass all permissions.",
        false => "",
    };
    ControlError::new(
        409,
        "bypass_refused",
        format!(
            "{why}. A schedule that an agent started from a phone adds, changes, enables or runs \
             must keep its permission checks.{lift}"
        ),
    )
}

/// One schedule enriched with computed display metadata for CLI/UI listing.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleSummary {
    pub schedule: Schedule,
    pub cadence_label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_run_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_run: Option<RunRecord>,
    pub launchd_label: String,
    pub installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_warning: Option<String>,
}

/// Target specification when creating or editing a schedule.
#[derive(Clone, Debug)]
pub enum TargetSpec {
    ExistingWorktree { worktree: Option<String> },
    NewWorktree { name_pattern: String, base_branch: Option<String> },
}

/// Parameters for `tempest schedule add`.
#[derive(Clone, Debug)]
pub struct AddScheduleParams {
    pub name: String,
    pub repo: Option<String>,
    pub target: TargetSpec,
    pub agent: ScheduledAgent,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub permission_mode: PermissionMode,
    pub prompt: String,
    pub cadence: ScheduleCadence,
    pub enabled: bool,
}

/// Parameters for `tempest schedule edit`.
#[derive(Clone, Debug, Default)]
pub struct EditScheduleParams {
    pub name: Option<String>,
    pub repo: Option<String>,
    pub target: Option<TargetSpec>,
    /// Update only `base_branch` on an existing `NewWorktree` schedule when
    /// `target` is `None`. Rejected on `ExistingWorktree` schedules.
    pub base_branch: Option<Option<String>>,
    pub agent: Option<ScheduledAgent>,
    pub model: Option<Option<String>>,
    pub effort: Option<Option<String>>,
    pub permission_mode: Option<PermissionMode>,
    pub prompt: Option<String>,
    pub cadence: Option<ScheduleCadence>,
    pub enabled: Option<bool>,
}

/// Result of `add`, `edit`, `enable`, or `disable`.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleMutationResult {
    pub schedule: Schedule,
    pub launchd_label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_run_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_warning: Option<String>,
}

/// Result of `remove`.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoveScheduleResult {
    pub id: String,
    pub name: String,
    pub launchd_label: String,
}

/// Options for `tempest schedule run`.
#[derive(Clone, Copy, Debug, Default)]
pub struct RunScheduleOptions {
    /// True when invoked by launchd (`--scheduled`). Enables catch-up detection
    /// and ignores runs if the schedule was paused.
    pub scheduled: bool,
    /// Bypass the global concurrency cap (still respects the per-schedule overlap lock).
    pub force: bool,
    /// Override wall-clock ms (for deterministic tests).
    pub now_ms: Option<u64>,
}

/// Result of `tempest schedule run`.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunScheduleResult {
    pub record: RunRecord,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<LaunchAgentResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prepare_script_error: Option<String>,
}

fn reject_ssh_spec(spec: Option<&str>) -> Result<(), ControlError> {
    if let Some(value) = spec
        && hosts::is_host_path(value.trim())
    {
        return Err(ControlError::new(
            400,
            "unsupported_on_host",
            without_secrets_in_plain_output(&format!(
                "Scheduled Work does not support SSH hosts ('{value}'); choose a local repository or worktree."
            )),
        ));
    }
    Ok(())
}

fn redact_control_error(mut err: ControlError) -> ControlError {
    err.message = without_secrets_in_plain_output(&err.message);
    err
}

fn resolve_repo_and_target(
    paths: &Paths,
    cwd: &str,
    repo_spec: Option<&str>,
    target_spec: &TargetSpec,
) -> Result<(String, ScheduleTarget), ControlError> {
    reject_ssh_spec(repo_spec)?;
    if let TargetSpec::ExistingWorktree { worktree } = target_spec {
        reject_ssh_spec(worktree.as_deref())?;
    }

    let manager = WorktreeManager::load(paths.clone(), PathResolver::default(), &|_| false);
    let repos = manager.repos();
    let worktrees = manager.all_worktrees();

    match target_spec {
        TargetSpec::ExistingWorktree { worktree } => {
            if let Some(wt_spec) = worktree.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                let wt = resolve::worktree(&repos, &worktrees, Some(wt_spec), Some(cwd))
                    .map_err(redact_control_error)?;
                if let Some(r_spec) = repo_spec.map(str::trim).filter(|s| !s.is_empty()) {
                    let repo = resolve::repo(&repos, &worktrees, Some(r_spec), Some(cwd))
                        .map_err(redact_control_error)?;
                    if wt.repo_path != repo.path {
                        return Err(redact_control_error(ControlError::bad_request(format!(
                            "Worktree '{}' belongs to '{}', not '{}'.",
                            wt.name, wt.repo_path, repo.name
                        ))));
                    }
                }
                Ok((
                    wt.repo_path.clone(),
                    ScheduleTarget::ExistingWorktree { worktree_path: wt.path.clone() },
                ))
            } else {
                let repo = resolve::repo(&repos, &worktrees, repo_spec, Some(cwd))
                    .map_err(redact_control_error)?;
                let wt = worktrees
                    .iter()
                    .find(|w| w.repo_path == repo.path && w.path == repo.path)
                    .or_else(|| worktrees.iter().find(|w| w.repo_path == repo.path))
                    .ok_or_else(|| {
                        redact_control_error(ControlError::not_found(
                            "workspace_not_found",
                            format!("No worktree found for repository '{}'.", repo.name),
                        ))
                    })?;
                Ok((
                    repo.path.clone(),
                    ScheduleTarget::ExistingWorktree { worktree_path: wt.path.clone() },
                ))
            }
        }
        TargetSpec::NewWorktree { name_pattern, base_branch } => {
            let repo = resolve::repo(&repos, &worktrees, repo_spec, Some(cwd))
                .map_err(redact_control_error)?;
            Ok((
                repo.path.clone(),
                ScheduleTarget::NewWorktree {
                    name_pattern: name_pattern.trim().to_owned(),
                    base_branch: base_branch
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                },
            ))
        }
    }
}

/// List all schedules (offline).
pub fn list_schedules(
    env: &ScheduleEnv<'_>,
    repo_filter: Option<&str>,
    enabled_filter: Option<bool>,
) -> Result<Vec<ScheduleSummary>, ControlError> {
    env.ensure_local("list")?;
    reject_ssh_spec(repo_filter)?;
    let store = ScheduleStore::of(env.paths);
    let history = HistoryStore::of(env.paths);
    let file = store.load();
    let now = now_ms();

    let resolved_repo_path = match repo_filter.map(str::trim).filter(|s| !s.is_empty()) {
        Some(spec) => {
            let manager =
                WorktreeManager::load(env.paths.clone(), PathResolver::default(), &|_| false);
            let repos = manager.repos();
            let worktrees = manager.all_worktrees();
            Some(resolve::repo(&repos, &worktrees, Some(spec), Some(env.cwd))?.path.clone())
        }
        None => None,
    };

    let matching: Vec<_> = file
        .schedules
        .into_iter()
        .filter(|s| resolved_repo_path.as_deref().is_none_or(|p| s.repo_path == p))
        .filter(|s| enabled_filter.is_none_or(|wanted| s.enabled == wanted))
        .collect();
    let latest_runs = if matching.is_empty() {
        std::collections::HashMap::new()
    } else {
        history.latest_by_schedule()
    };
    let summaries = matching
        .into_iter()
        .map(|schedule| {
            let cadence_label = schedule.cadence.describe();
            let next_run_at = schedule.next_run_ms(now).map(iso8601);
            let last_run = latest_runs.get(&schedule.id).cloned();
            let launchd_label = env.backend.label_for(&schedule.id);
            let installed = env.backend.status(&schedule.id).is_some_and(|st| st.loaded);
            let permission_warning = schedule.permission_mode.warning().map(str::to_owned);
            ScheduleSummary {
                schedule,
                cadence_label,
                next_run_at,
                last_run,
                launchd_label,
                installed,
                permission_warning,
            }
        })
        .collect();
    Ok(summaries)
}

/// Create a new schedule and register its LaunchAgent if enabled, all inside a
/// single locked store transaction.
pub fn add_schedule(
    env: &ScheduleEnv<'_>,
    params: AddScheduleParams,
) -> Result<ScheduleMutationResult, ControlError> {
    env.ensure_local("add")?;
    let (repo_path, target) =
        resolve_repo_and_target(env.paths, env.cwd, params.repo.as_deref(), &params.target)?;
    let now = iso8601(now_ms());
    let schedule = Schedule {
        id: new_schedule_id(),
        name: params.name.trim().to_owned(),
        repo_path,
        target,
        agent: params.agent,
        model: params.model.map(|m| m.trim().to_owned()).filter(|m| !m.is_empty()),
        effort: params.effort.map(|e| e.trim().to_owned()).filter(|e| !e.is_empty()),
        permission_mode: params.permission_mode,
        prompt: params.prompt.trim().to_owned(),
        cadence: params.cadence.normalized(),
        enabled: params.enabled,
        created_at: now.clone(),
        updated_at: now.clone(),
        enabled_at: params.enabled.then_some(now),
        hc_session_override: env
            .hc_session_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        refuse_bypass: env.caller_refuses_bypass()?,
        unknown: Map::new(),
    };
    validate_schedule(&schedule)
        .map_err(|msg| ControlError::bad_request(without_secrets_in_plain_output(&msg)))?;
    if schedule.refuse_bypass
        && let Some(why) = without_checks(&schedule, &AppConfig::load(env.paths))
    {
        return Err(bypass_refused(&why, false));
    }

    let store = ScheduleStore::of(env.paths);
    let saved = store.transact(
        |file| {
            env.sync_backend(&schedule)?;
            file.schedules.push(schedule.clone());
            Ok(schedule.clone())
        },
        |err| ControlError::new(500, "schedule_save_failed", err),
        |created| {
            // Writing schedules.json failed after launchd install: roll back launchd.
            if created.enabled { env.backend.uninstall(&created.id) } else { Ok(()) }
        },
    )?;

    let next_run_at = saved.next_run_ms(now_ms()).map(iso8601);
    let permission_warning = saved.permission_mode.warning().map(str::to_owned);
    let launchd_label = env.backend.label_for(&saved.id);
    Ok(ScheduleMutationResult { schedule: saved, launchd_label, next_run_at, permission_warning })
}

/// Edit an existing schedule and re-sync its LaunchAgent inside a single locked
/// store transaction, so concurrent edits (e.g. rename + pause) merge cleanly
/// and never overwrite each other.
pub fn edit_schedule(
    env: &ScheduleEnv<'_>,
    id_or_name: &str,
    patch: EditScheduleParams,
) -> Result<ScheduleMutationResult, ControlError> {
    env.ensure_local("edit")?;
    let refuse_bypass = env.caller_refuses_bypass()?;
    edit_schedule_as(env, id_or_name, patch, refuse_bypass)
}

/// [`edit_schedule`] for a caller that must keep its permission checks, or not.
fn edit_schedule_as(
    env: &ScheduleEnv<'_>,
    id_or_name: &str,
    patch: EditScheduleParams,
    refuse_bypass: bool,
) -> Result<ScheduleMutationResult, ControlError> {
    reject_ssh_spec(patch.repo.as_deref())?;
    let store = ScheduleStore::of(env.paths);
    let config = refuse_bypass.then(|| AppConfig::load(env.paths));

    let (saved, _previous) = store.transact(
        |file| {
            let current = file.find(id_or_name).cloned().map_err(|msg| {
                ControlError::not_found("schedule_not_found", without_secrets_in_plain_output(&msg))
            })?;
            validate_schedule_id(&current.id)
                .map_err(|msg| ControlError::bad_request(without_secrets_in_plain_output(&msg)))?;

            let (new_repo_path, mut new_target) = match (&patch.repo, &patch.target) {
                (None, None) => (current.repo_path.clone(), current.target.clone()),
                (repo, Some(target_spec)) => resolve_repo_and_target(
                    env.paths,
                    env.cwd,
                    repo.as_deref().or(Some(current.repo_path.as_str())),
                    target_spec,
                )?,
                (Some(repo), None) => {
                    let target_spec = match &current.target {
                        ScheduleTarget::ExistingWorktree { .. } => {
                            TargetSpec::ExistingWorktree { worktree: None }
                        }
                        ScheduleTarget::NewWorktree { name_pattern, base_branch } => {
                            TargetSpec::NewWorktree {
                                name_pattern: name_pattern.clone(),
                                base_branch: base_branch.clone(),
                            }
                        }
                    };
                    resolve_repo_and_target(env.paths, env.cwd, Some(repo.as_str()), &target_spec)?
                }
            };

            if let Some(base_branch_patch) = &patch.base_branch {
                match &mut new_target {
                    ScheduleTarget::NewWorktree { base_branch, .. } => {
                        *base_branch = base_branch_patch
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                    }
                    ScheduleTarget::ExistingWorktree { .. } => {
                        return Err(ControlError::bad_request(
                            "--base-branch applies only to new-worktree schedules (pass --new-worktree <pattern> to switch target mode)",
                        ));
                    }
                }
            }

            let now = iso8601(now_ms());
            let mut updated = current.clone();
            if let Some(name) = &patch.name {
                updated.name = name.trim().to_owned();
            }
            updated.repo_path = new_repo_path;
            updated.target = new_target;
            if let Some(agent) = patch.agent {
                updated.agent = agent;
            }
            if let Some(model) = &patch.model {
                updated.model =
                    model.as_deref().map(str::trim).filter(|m| !m.is_empty()).map(str::to_owned);
            }
            if let Some(effort) = &patch.effort {
                updated.effort =
                    effort.as_deref().map(str::trim).filter(|e| !e.is_empty()).map(str::to_owned);
            }
            if let Some(mode) = patch.permission_mode {
                updated.permission_mode = mode;
            }
            if let Some(prompt) = &patch.prompt {
                updated.prompt = prompt.trim().to_owned();
            }
            if let Some(cadence) = &patch.cadence {
                updated.cadence = cadence.normalized();
            }
            if let Some(enabled) = patch.enabled {
                if enabled && !updated.enabled {
                    updated.enabled_at = Some(now.clone());
                }
                updated.enabled = enabled;
            }
            updated.updated_at = now;
            validate_schedule(&updated)
                .map_err(|msg| ControlError::bad_request(without_secrets_in_plain_output(&msg)))?;
            if let Some(config) = &config {
                // Not one that ran without checks before, either: that is
                // the user's choice for it, not the agent's to touch.
                if let Some(why) =
                    without_checks(&current, config).or_else(|| without_checks(&updated, config))
                {
                    return Err(bypass_refused(&why, false));
                }
                updated.refuse_bypass = true;
            } else if patch.permission_mode == Some(PermissionMode::Bypass) {
                // The user has decided about this one.
                updated.refuse_bypass = false;
            }

            env.sync_backend(&updated)?;
            let slot = file.find_mut(&current.id).map_err(|msg| {
                ControlError::not_found("schedule_not_found", without_secrets_in_plain_output(&msg))
            })?;
            *slot = updated.clone();
            Ok((updated, current))
        },
        |err| ControlError::new(500, "schedule_save_failed", err),
        |(_updated, previous)| {
            // Saving schedules.json failed after launchd sync: restore prior job state.
            env.sync_backend(previous).map_err(|e| e.message)
        },
    )?;

    let next_run_at = saved.next_run_ms(now_ms()).map(iso8601);
    let permission_warning = saved.permission_mode.warning().map(str::to_owned);
    let launchd_label = env.backend.label_for(&saved.id);
    Ok(ScheduleMutationResult { schedule: saved, launchd_label, next_run_at, permission_warning })
}

/// Enable or disable (pause) a schedule and update its LaunchAgent. Any agent
/// may pause one: that starts nothing.
pub fn set_schedule_enabled(
    env: &ScheduleEnv<'_>,
    id_or_name: &str,
    enabled: bool,
) -> Result<ScheduleMutationResult, ControlError> {
    env.ensure_local("edit")?;
    let refuse_bypass = enabled && env.caller_refuses_bypass()?;
    let patch = EditScheduleParams { enabled: Some(enabled), ..Default::default() };
    edit_schedule_as(env, id_or_name, patch, refuse_bypass)
}

/// Uninstall a schedule's LaunchAgent and delete it from `schedules.json`
/// inside a single locked store transaction.
pub fn remove_schedule(
    env: &ScheduleEnv<'_>,
    id_or_name: &str,
) -> Result<RemoveScheduleResult, ControlError> {
    env.ensure_local("remove")?;
    let store = ScheduleStore::of(env.paths);
    let removed = store.transact(
        |file| {
            let target = file.find(id_or_name).cloned().map_err(|msg| {
                ControlError::not_found("schedule_not_found", without_secrets_in_plain_output(&msg))
            })?;
            validate_schedule_id(&target.id)
                .map_err(|msg| ControlError::bad_request(without_secrets_in_plain_output(&msg)))?;
            env.backend
                .uninstall(&target.id)
                .map_err(|err| ControlError::new(500, "scheduler_error", err))?;
            file.schedules.retain(|s| s.id != target.id);
            Ok(target)
        },
        |err| ControlError::new(500, "schedule_save_failed", err),
        |target| {
            if target.enabled { env.sync_backend(target).map_err(|e| e.message) } else { Ok(()) }
        },
    )?;
    HistoryStore::of(env.paths).remove_schedule_state(&removed.id);

    Ok(RemoveScheduleResult {
        id: removed.id.clone(),
        name: removed.name,
        launchd_label: env.backend.label_for(&removed.id),
    })
}

/// Read run history, newest first.
pub fn schedule_history(
    env: &ScheduleEnv<'_>,
    id_or_name: Option<&str>,
    limit: Option<usize>,
) -> Result<Vec<RunRecord>, ControlError> {
    env.ensure_local("history")?;
    let schedule_id = match id_or_name.map(str::trim).filter(|s| !s.is_empty()) {
        Some(query) => {
            let store = ScheduleStore::of(env.paths);
            let file = store.load();
            match file.find(query) {
                Ok(schedule) => Some(schedule.id.clone()),
                Err(_) => Some(query.to_owned()),
            }
        }
        None => None,
    };
    let history = HistoryStore::of(env.paths);
    Ok(history.list(schedule_id.as_deref(), Some(limit.unwrap_or(50).clamp(1, 500))))
}

#[doc(hidden)]
pub type AfterReservationsHook<'a> = &'a dyn Fn(&[String]);
#[doc(hidden)]
pub type CrashAfterLaunchHook<'a> = &'a dyn Fn(&LaunchAgentResult) -> bool;
#[doc(hidden)]
pub type AmbiguousLaunchErrHook<'a> = &'a dyn Fn(&LaunchAgentResult) -> Option<ControlError>;

/// Deterministic fault/interleaving hooks used by integration tests to exercise
/// reservation-to-terminal handoff and crash-after-launch recovery.
#[doc(hidden)]
#[derive(Default)]
pub struct RunHooks<'a> {
    /// Invoked under [`ConcurrencyGateLock`] immediately after snapshotting
    /// live reservations and BEFORE querying `herdr-core` sessions.
    pub after_reservations_snapshot: Option<AfterReservationsHook<'a>>,
    /// Invoked immediately after `control.launch` succeeds, BEFORE confirming
    /// the durable slot marker or writing history. Returning `true` simulates
    /// an abrupt process exit right after `herdr-core` accepted the launch.
    pub simulate_crash_after_launch: Option<CrashAfterLaunchHook<'a>>,
    /// Invoked immediately after `control.launch` succeeds; returning `Some(err)`
    /// simulates a client-side error on an ambiguous launch that `herdr-core`
    /// actually accepted, exercising run-label reconciliation.
    pub simulate_ambiguous_launch_err: Option<AmbiguousLaunchErrHook<'a>>,
}

/// Execute a schedule (`tempest schedule run <id>`).
pub fn run_schedule(
    env: &ScheduleEnv<'_>,
    id_or_name: &str,
    opts: RunScheduleOptions,
    connect: &mut dyn FnMut() -> Result<Control, ControlError>,
) -> Result<RunScheduleResult, ControlError> {
    run_schedule_with_hooks(env, id_or_name, opts, connect, &RunHooks::default())
}

/// Execute a schedule with deterministic integration-test hooks.
#[doc(hidden)]
pub fn run_schedule_with_hooks(
    env: &ScheduleEnv<'_>,
    id_or_name: &str,
    opts: RunScheduleOptions,
    connect: &mut dyn FnMut() -> Result<Control, ControlError>,
    hooks: &RunHooks<'_>,
) -> Result<RunScheduleResult, ControlError> {
    env.ensure_local("run")?;
    let store = ScheduleStore::of(env.paths);
    let history = HistoryStore::of(env.paths);
    let file = store.load();
    let schedule = file.find(id_or_name).cloned().map_err(|msg| {
        ControlError::not_found("schedule_not_found", without_secrets_in_plain_output(&msg))
    })?;
    // Validate the persisted schedule before acquiring locks or causing side effects
    // (guards against hand-edited schedules.json containing path-like IDs or SSH paths).
    validate_schedule(&schedule)
        .map_err(|msg| ControlError::bad_request(without_secrets_in_plain_output(&msg)))?;
    let safe_schedule_name =
        without_secrets_in_plain_path(&schedule.name).replace(['\r', '\n'], " ");
    let max_concurrent = file.effective_max_concurrent_runs();

    let now = opts.now_ms.unwrap_or_else(now_ms);
    let started_at = iso8601(now);
    let run_id = format!("run-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);

    let make_raw_record = |trigger: RunTrigger,
                           scheduled_for: Option<String>,
                           outcome: RunOutcome,
                           worktree_path: Option<String>,
                           agent_id: Option<String>,
                           error: Option<String>,
                           warning: Option<String>| RunRecord {
        id: run_id.clone(),
        schedule_id: schedule.id.clone(),
        schedule_name: schedule.name.clone(),
        started_at: started_at.clone(),
        scheduled_for,
        trigger,
        outcome,
        worktree_path,
        agent_id,
        error,
        warning,
        unknown: Map::new(),
    };

    let make_record = |trigger: RunTrigger,
                       scheduled_for: Option<String>,
                       outcome: RunOutcome,
                       worktree_path: Option<String>,
                       agent_id: Option<String>,
                       error: Option<String>,
                       warning: Option<String>| {
        let mut record = make_raw_record(
            trigger,
            scheduled_for,
            outcome,
            worktree_path,
            agent_id,
            error,
            warning,
        );
        record.redact_secrets();
        record
    };

    let append_history = |record: &mut RunRecord| {
        let mut to_store = record.clone();
        to_store.redact_secrets();
        if let Err(err) = history.append(&to_store) {
            let msg = format!("Failed to write run history: {err}");
            record.warning = Some(match record.warning.take() {
                Some(prev) => format!("{prev}; {msg}"),
                None => msg,
            });
        }
        record.redact_secrets();
    };

    // If launchd fired a stale trigger for a paused schedule, skip quietly.
    if opts.scheduled && !schedule.enabled {
        let mut record = make_raw_record(
            RunTrigger::Scheduled,
            None,
            RunOutcome::SkippedDuplicate,
            None,
            None,
            Some("Skipped: schedule is paused.".into()),
            None,
        );
        append_history(&mut record);
        return Ok(RunScheduleResult { record, agent: None, prepare_script_error: None });
    }

    // 1. Per-schedule overlap lock (prevents two simultaneous `schedule run` processes).
    let Some(_schedule_lock) =
        ScheduleLock::try_acquire(env.paths, &schedule.id).map_err(|err| {
            ControlError::new(
                500,
                "lock_failed",
                without_secrets_in_plain_output(&format!("Could not acquire schedule lock: {err}")),
            )
        })?
    else {
        let trigger = if opts.scheduled { RunTrigger::Scheduled } else { RunTrigger::Manual };
        let mut record = make_raw_record(
            trigger,
            None,
            RunOutcome::SkippedOverlap,
            None,
            None,
            Some("Skipped: another run of this schedule is already starting.".into()),
            None,
        );
        append_history(&mut record);
        return Ok(RunScheduleResult { record, agent: None, prepare_script_error: None });
    };

    let target_session = resolved_session_for_schedule(env.paths, &schedule);
    let mut connect_target = || -> Result<Control, ControlError> {
        if let Some(conn) = env.connect_session {
            return conn(Some(target_session.as_str()), true)?.ok_or_else(|| {
                ControlError::new(
                    503,
                    "tempest_not_running",
                    format!("Could not reach herdr-core session '{target_session}'."),
                )
            });
        }
        connect()
    };

    // 2. Catch-up decision & interrupted-claim reconciliation for scheduled triggers.
    let (trigger, scheduled_slot_ms, scheduled_for) = if opts.scheduled {
        // Read durable per-schedule slot state strictly (fail closed on I/O or corruption).
        let state = match history.read_schedule_state(&schedule.id) {
            Ok(state) => state,
            Err(err) => {
                let error = ControlError::new(
                    500,
                    "schedule_state_error",
                    without_secrets_in_plain_output(&format!(
                        "Could not read durable schedule state for '{}': {err}",
                        schedule.id
                    )),
                );
                let record = make_record(
                    RunTrigger::Scheduled,
                    None,
                    RunOutcome::Failed,
                    None,
                    None,
                    Some(error.message.clone()),
                    None,
                );
                let _ = history.append(&record);
                env.notifier.notify(
                    &format!("Tempest schedule failed: {safe_schedule_name}"),
                    &record
                        .error
                        .as_deref()
                        .unwrap_or(&error.message)
                        .replace(['\r', '\n', '\t'], " "),
                );
                return Err(error);
            }
        };

        let prev_slot = schedule.cadence.prev_run_ms(now);
        // If a prior attempt crashed after claiming `prev_slot` right before launch,
        // reconcile against herdr-core (including finished terminals via `all_sessions`,
        // promoting the slot if the run label is present) and refuse a duplicate launch.
        if let Some(claim) = state.pending_claim.as_ref()
            && prev_slot == Some(claim.slot_ms)
        {
            let mut reconciled_agent = None;
            if let Ok(ctrl) = connect_target()
                && let Ok(sessions) = ctrl.all_sessions()
                && let Some(found) = sessions.iter().find(|t| {
                    t.labels.get(labels::SCHEDULE_RUN).map(String::as_str)
                        == Some(claim.run_id.as_str())
                })
            {
                reconciled_agent = Some(
                    found
                        .labels
                        .get(labels::TERMINAL)
                        .cloned()
                        .unwrap_or_else(|| found.address.clone()),
                );
                let _ = history.confirm_scheduled_slot(&schedule.id, claim.slot_ms);
            }
            let reason = match reconciled_agent {
                Some(agent_id) => format!(
                    "Skipped: interrupted prior attempt ({}) for this slot already launched agent {agent_id}.",
                    claim.run_id
                ),
                None => format!(
                    "Skipped: a prior attempt ({}) for this slot was interrupted during launch; refusing duplicate run.",
                    claim.run_id
                ),
            };
            let mut record = make_raw_record(
                RunTrigger::Scheduled,
                prev_slot.map(iso8601),
                RunOutcome::SkippedDuplicate,
                None,
                None,
                Some(reason),
                None,
            );
            append_history(&mut record);
            return Ok(RunScheduleResult { record, agent: None, prepare_script_error: None });
        }

        let last_slot = history.last_scheduled_slot_ms(&schedule.id);
        match decide_catch_up(prev_slot, now, schedule.enabled_at_ms(), last_slot) {
            CatchUpDecision::OnTime { scheduled_for_ms } => {
                (RunTrigger::Scheduled, Some(scheduled_for_ms), Some(iso8601(scheduled_for_ms)))
            }
            CatchUpDecision::CatchUp { scheduled_for_ms } => {
                (RunTrigger::CatchUp, Some(scheduled_for_ms), Some(iso8601(scheduled_for_ms)))
            }
            CatchUpDecision::Skip { reason } => {
                let mut record = make_raw_record(
                    RunTrigger::Scheduled,
                    prev_slot.map(iso8601),
                    RunOutcome::SkippedDuplicate,
                    None,
                    None,
                    Some(reason),
                    None,
                );
                append_history(&mut record);
                return Ok(RunScheduleResult { record, agent: None, prepare_script_error: None });
            }
        }
    } else {
        (RunTrigger::Manual, None, None)
    };

    // Helper to record failure + post notification on error.
    let fail = |worktree_path: Option<String>,
                mut error: ControlError|
     -> Result<RunScheduleResult, ControlError> {
        error.message = without_secrets_in_plain_output(&error.message);
        let record = make_record(
            trigger,
            scheduled_for.clone(),
            RunOutcome::Failed,
            worktree_path,
            None,
            Some(error.message.clone()),
            None,
        );
        let _ = history.append(&record);
        env.notifier.notify(
            &format!("Tempest schedule failed: {safe_schedule_name}"),
            &record.error.as_deref().unwrap_or(&error.message).replace(['\r', '\n', '\t'], " "),
        );
        Err(error)
    };

    // Asked here as well as by `launch`, which looks for the caller only in
    // the session this schedule runs in, and before a worktree is made.
    let refuse_bypass = match env.caller_refuses_bypass() {
        Ok(caller_refuses) => schedule.refuse_bypass || caller_refuses,
        Err(error) => return fail(None, error),
    };
    if refuse_bypass && let Some(why) = without_checks(&schedule, &AppConfig::load(env.paths)) {
        return fail(None, bypass_refused(&why, schedule.refuse_bypass));
    }

    // 3. Connect to this schedule's target herdr-core session (honoring persisted
    //    `hc_session_override` so manual CLI, GUI, and launchd always agree).
    let mut control = match connect_target() {
        Ok(control) => control,
        Err(error) => return fail(None, error),
    };

    // 4. Short-lived concurrency gate: snapshot live reservations BEFORE querying
    //    herdr-core terminals and union both sets by `SCHEDULE_RUN` identity so
    //    a reservation-to-terminal handoff can neither under-count nor double-count,
    //    then claim our `SlotReservation` and release the gate BEFORE slow worktree
    //    creation / prepare scripts / agent launch.
    let _reservation = {
        let Some(_gate_lock) = ConcurrencyGateLock::acquire(env.paths, CONCURRENCY_GATE_WAIT)
            .map_err(|err| {
                ControlError::new(
                    500,
                    "lock_failed",
                    without_secrets_in_plain_output(&format!(
                        "Could not acquire concurrency gate: {err}"
                    )),
                )
            })?
        else {
            let mut record = make_raw_record(
                trigger,
                scheduled_for,
                RunOutcome::SkippedConcurrencyCap,
                None,
                None,
                Some("Skipped: timed out waiting for concurrent schedule launches.".into()),
                None,
            );
            append_history(&mut record);
            return Ok(RunScheduleResult { record, agent: None, prepare_script_error: None });
        };

        // Step A: Snapshot reservations FIRST and fail closed on enumeration errors.
        let reserved_run_ids = match SlotReservation::active_run_ids(env.paths) {
            Ok(ids) => ids,
            Err(err) => {
                return fail(
                    None,
                    ControlError::new(
                        500,
                        "reservation_read_failed",
                        format!("Could not read active schedule reservations: {err}"),
                    ),
                );
            }
        };
        if let Some(hook) = hooks.after_reservations_snapshot {
            hook(&reserved_run_ids);
        }

        // Step B: Snapshot terminals SECOND so any run that dropped its reservation
        // after Step A is already in `reserved_run_ids`, and any run already visible
        // in both is deduplicated by `SCHEDULE_RUN`.
        let sessions = match control.sessions() {
            Ok(sessions) => sessions,
            Err(error) => return fail(None, error),
        };
        let same_schedule_active = sessions.iter().any(|terminal| {
            terminal.labels.get(labels::SCHEDULE).map(String::as_str) == Some(schedule.id.as_str())
                && terminal_counts_as_active(terminal.is_live(), terminal.reported_state())
        });
        if same_schedule_active {
            let mut record = make_raw_record(
                trigger,
                scheduled_for,
                RunOutcome::SkippedOverlap,
                None,
                None,
                Some("Skipped: a previous run of this schedule is still active.".into()),
                None,
            );
            append_history(&mut record);
            return Ok(RunScheduleResult { record, agent: None, prepare_script_error: None });
        }

        let mut ledger = match ActiveRunLedger::load(env.paths) {
            Ok(ledger) => ledger,
            Err(err) => {
                return fail(
                    None,
                    ControlError::new(
                        500,
                        "active_ledger_read_failed",
                        format!("Could not read active schedule runs ledger: {err}"),
                    ),
                );
            }
        };

        if !opts.force {
            let mut active_terminal_runs: Vec<(Option<String>, String)> = sessions
                .iter()
                .filter(|terminal| {
                    terminal.labels.contains_key(labels::SCHEDULE)
                        && terminal_counts_as_active(terminal.is_live(), terminal.reported_state())
                })
                .map(|terminal| {
                    (
                        terminal.labels.get(labels::SCHEDULE_RUN).cloned(),
                        terminal
                            .labels
                            .get(labels::TERMINAL)
                            .cloned()
                            .unwrap_or_else(|| terminal.address.clone()),
                    )
                })
                .collect();

            // Reconcile store-wide concurrency across ALL distinct peer `herdr-core`
            // sessions: both from the durable active-runs ledger (so removing a
            // schedule while its agent is still running never loses track of that
            // peer core) and from current schedule definitions, resolving unnamed
            // schedules purely from the store's config directory (never caller env).
            let mut peer_sessions: Vec<String> = Vec::new();
            for s in ledger.sessions() {
                if s != target_session && !peer_sessions.contains(&s) {
                    peer_sessions.push(s);
                }
            }
            for other in &file.schedules {
                let resolved = resolved_session_for_schedule(env.paths, other);
                if resolved != target_session && !peer_sessions.contains(&resolved) {
                    peer_sessions.push(resolved);
                }
            }
            for peer_session in &peer_sessions {
                let peer_ctrl = match env.connect_session {
                    Some(conn) => conn(Some(peer_session.as_str()), false),
                    None => connect_peer_session_default(env.paths, Some(peer_session.as_str())),
                };
                match peer_ctrl {
                    Ok(Some(ctrl)) => match ctrl.sessions() {
                        Ok(peer_list) => {
                            for terminal in peer_list {
                                if terminal.labels.contains_key(labels::SCHEDULE)
                                    && terminal_counts_as_active(
                                        terminal.is_live(),
                                        terminal.reported_state(),
                                    )
                                {
                                    active_terminal_runs.push((
                                        terminal.labels.get(labels::SCHEDULE_RUN).cloned(),
                                        terminal
                                            .labels
                                            .get(labels::TERMINAL)
                                            .cloned()
                                            .unwrap_or_else(|| terminal.address.clone()),
                                    ));
                                }
                            }
                        }
                        Err(err) => return fail(None, err),
                    },
                    Ok(None) => {}
                    Err(err) => return fail(None, err),
                }
            }

            // Prune finished runs from the store-wide active-runs ledger now that
            // every tracked session has been queried.
            let mut live_run_ids: HashSet<String> = reserved_run_ids.iter().cloned().collect();
            for (rid, _) in &active_terminal_runs {
                if let Some(rid) = rid {
                    live_run_ids.insert(rid.clone());
                }
            }
            if ledger.prune(&live_run_ids) {
                let _ = ledger.save(env.paths);
            }

            let total_active = count_unique_active_runs(&reserved_run_ids, &active_terminal_runs);
            if concurrency_cap_reached(total_active, max_concurrent) {
                let mut record = make_raw_record(
                    trigger,
                    scheduled_for,
                    RunOutcome::SkippedConcurrencyCap,
                    None,
                    None,
                    Some(format!(
                        "Skipped: {total_active} scheduled runs already active (limit: {max_concurrent})."
                    )),
                    None,
                );
                append_history(&mut record);
                return Ok(RunScheduleResult { record, agent: None, prepare_script_error: None });
            }
        }

        let reservation = SlotReservation::acquire(env.paths, &run_id).map_err(|err| {
            ControlError::new(
                500,
                "lock_failed",
                without_secrets_in_plain_output(&format!(
                    "Could not reserve concurrency slot: {err}"
                )),
            )
        })?;
        ledger.runs.insert(run_id.clone(), target_session.clone());
        if let Err(err) = ledger.save(env.paths) {
            return fail(
                None,
                ControlError::new(
                    500,
                    "active_ledger_write_failed",
                    format!("Could not persist active schedule runs ledger: {err}"),
                ),
            );
        }
        reservation
    };

    // 5. Prepare the target worktree OUTSIDE the global concurrency gate.
    let (worktree_path, prepare_script_error, prepare_secrets) = match &schedule.target {
        ScheduleTarget::ExistingWorktree { worktree_path } => {
            if !Path::new(worktree_path).is_dir() {
                return fail(
                    Some(worktree_path.clone()),
                    ControlError::not_found(
                        "workspace_not_found",
                        format!(
                            "Worktree directory no longer exists: {}",
                            without_secrets_in_plain_path(worktree_path)
                        ),
                    ),
                );
            }
            (worktree_path.clone(), None, CollectedSecrets::default())
        }
        ScheduleTarget::NewWorktree { name_pattern, base_branch } => {
            let repos = control.manager().repos();
            let repo = match repos.iter().find(|r| r.path == schedule.repo_path).cloned() {
                Some(repo) => repo,
                None => {
                    return fail(
                        None,
                        ControlError::not_found(
                            "repo_not_found",
                            format!(
                                "Repository is no longer configured in Tempest: {}",
                                without_secrets_in_plain_path(&schedule.repo_path)
                            ),
                        ),
                    );
                }
            };
            let existing: HashSet<String> =
                control.manager().worktrees(&repo.id).into_iter().map(|w| w.name).collect();
            let local_now = LocalDateTime::from_epoch_ms(now)
                .unwrap_or_else(|| LocalDateTime::new(1970, 1, 1, 0, 0));
            let name = expand_worktree_pattern(
                name_pattern,
                &schedule.name,
                local_now,
                now / 1000,
                &existing,
            );
            match control.manager().create_worktree_from_base(
                &repo.id,
                &name,
                base_branch.as_deref(),
            ) {
                Ok(created) => {
                    (created.worktree.path, created.prepare_error, created.prepare_secrets)
                }
                Err(err) => {
                    return fail(
                        None,
                        ControlError::new(
                            400,
                            "workspace_create_failed",
                            format!("Failed to create worktree '{name}': {}", err.0),
                        ),
                    );
                }
            }
        }
    };

    let fail_after_prepare = |worktree_path: Option<String>, mut error: ControlError| {
        error.message = without_secrets_in_output_with_extra(&error.message, &prepare_secrets);
        fail(worktree_path, error)
    };

    // 6. Persist a pre-launch durable slot claim BEFORE contacting herdr-core to
    //    launch the agent (fail closed if the claim cannot be written).
    if let Some(slot_ms) = scheduled_slot_ms
        && let Err(err) = history.claim_scheduled_slot(&schedule.id, slot_ms, &run_id, now)
    {
        return fail_after_prepare(
            Some(worktree_path),
            ControlError::new(
                500,
                "schedule_claim_failed",
                format!("Could not persist pre-launch slot claim: {err}"),
            ),
        );
    }

    // 7. Launch the agent through the same path as `tempest agent launch`.
    let launch_params = LaunchAgentParams {
        agent: Some(AgentKind::from(schedule.agent)),
        prompt: Some(schedule.prompt.clone()),
        worktree: Some(worktree_path.clone()),
        cwd_fallback: None,
        model: schedule.model.clone(),
        effort: schedule.effort.clone(),
        plan_mode: schedule.permission_mode == PermissionMode::Plan,
        omlx: false,
        permission_mode: Some(schedule.permission_mode),
        refuse_bypass,
        request_id: None,
        label: Some(schedule.name.clone()),
        focus: false,
        notify_on_complete: None,
        from_agent_id: None,
        no_header: true,
        schedule_id: Some(schedule.id.clone()),
        schedule_run_id: Some(run_id.clone()),
    };
    let launch_outcome = match control.launch(launch_params) {
        Ok(agent) => {
            if let Some(sim) = hooks.simulate_ambiguous_launch_err
                && let Some(err) = sim(&agent)
            {
                Err(err)
            } else {
                Ok(agent)
            }
        }
        Err(error) if error.code == "bypass_refused" => {
            Err(bypass_refused(&error.message, schedule.refuse_bypass))
        }
        Err(error) => Err(error),
    };

    let mut warnings = Vec::new();
    if let Some(prep) = &prepare_script_error {
        warnings.push(prep.clone());
    }

    let launched = match launch_outcome {
        Ok(agent) => {
            if let Some(crash_hook) = hooks.simulate_crash_after_launch
                && crash_hook(&agent)
            {
                return Err(ControlError::new(
                    500,
                    "simulated_crash_after_launch",
                    "Simulated interruption immediately after herdr-core accepted launch.",
                ));
            }
            agent
        }
        Err(error) => {
            // Reconcile ambiguous launch result using `all_sessions()` (which
            // includes already-finished terminals) and the `SCHEDULE_RUN` label.
            match control.all_sessions() {
                Ok(sessions) => {
                    if let Some(found) = sessions.iter().find(|t| {
                        t.labels.get(labels::SCHEDULE_RUN).map(String::as_str)
                            == Some(run_id.as_str())
                    }) {
                        let agent_id = found
                            .labels
                            .get(labels::TERMINAL)
                            .cloned()
                            .unwrap_or_else(|| found.address.clone());
                        warnings.push(format!(
                            "Launch returned an error ({}), but herdr-core started agent {agent_id} for this run.",
                            error.message
                        ));
                        let kind = AgentKind::from(schedule.agent);
                        LaunchAgentResult {
                            id: agent_id,
                            kind,
                            label: schedule.name.clone(),
                            worktree_path: worktree_path.clone(),
                            worktree_id: None,
                            worktree_name: None,
                            pid: found.pid,
                            parent_agent_id: None,
                            activity_capabilities: ActivityCapabilities::of(kind, None, None),
                            header_attached: false,
                            notify_on_complete: found
                                .labels
                                .get(labels::NOTIFY_ON_COMPLETE)
                                .map(String::as_str)
                                != Some("0"),
                            omlx: found.labels.get(labels::OMLX).map(String::as_str) == Some("1"),
                        }
                    } else if error.status < 500 {
                        // Authoritative pre-submission or client-side rejection (4xx)
                        // AND confirmed absent in `all_sessions()`: safe to clear claim.
                        if scheduled_slot_ms.is_some()
                            && let Err(clear_err) =
                                history.clear_pending_claim(&schedule.id, &run_id)
                        {
                            return fail_after_prepare(
                                Some(worktree_path),
                                ControlError::new(
                                    error.status,
                                    &error.code,
                                    format!(
                                        "{}; also failed to clear pending slot claim: {clear_err}",
                                        error.message
                                    ),
                                ),
                            );
                        }
                        return fail_after_prepare(Some(worktree_path), error);
                    } else {
                        // 5xx / transport error is ambiguous (e.g. reply lost and
                        // terminal pruned or core restarted): retain `pending_claim`
                        // to prevent a duplicate unattended run of the same slot.
                        return fail_after_prepare(Some(worktree_path), error);
                    }
                }
                Err(_) => {
                    // Could not query herdr-core to confirm: keep `pending_claim` on disk
                    // (fail closed against duplicate launch on replay).
                    return fail_after_prepare(Some(worktree_path), error);
                }
            }
        }
    };

    // 8. Promote durable slot marker (clearing pending claim) and publish history
    //    record atomically, surfacing any write warnings.
    if let Some(slot_ms) = scheduled_slot_ms
        && let Err(err) = history.confirm_scheduled_slot(&schedule.id, slot_ms)
    {
        warnings.push(format!("Failed to persist schedule slot state: {err}"));
    }
    let mut record = make_raw_record(
        trigger,
        scheduled_for,
        RunOutcome::Launched,
        Some(worktree_path),
        Some(launched.id.clone()),
        None,
        (!warnings.is_empty()).then(|| warnings.join("; ")),
    );
    let mut to_store = record.clone();
    to_store.redact_secrets_with_extra(&prepare_secrets);
    if let Err(err) = history.append(&to_store) {
        let msg = format!("Failed to persist run history: {err}");
        record.warning = Some(match record.warning.take() {
            Some(prev) => format!("{prev}; {msg}"),
            None => msg,
        });
    }
    let mut prepare_script_error = prepare_script_error;
    {
        let mut fields: Vec<&mut String> = Vec::with_capacity(2);
        if let Some(warning) = record.warning.as_mut() {
            fields.push(warning);
        }
        if let Some(prep) = prepare_script_error.as_mut() {
            fields.push(prep);
        }
        without_secrets_in_output_fields_with_extra(&mut fields, &prepare_secrets);
    }
    record.redact_secrets_with_extra(&prepare_secrets);
    let mut launched = launched;
    launched.worktree_path = without_secrets_in_plain_path(&launched.worktree_path);
    launched.label = without_secrets_in_plain_path(&launched.label);
    if let Some(wt_name) = launched.worktree_name.as_mut() {
        *wt_name = without_secrets_in_plain_path(wt_name);
    }
    Ok(RunScheduleResult { record, agent: Some(launched), prepare_script_error })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applescript_escaping_neutralizes_quotes_backslashes_and_newlines() {
        assert_eq!(
            applescript_escape("line 1\n\"quoted\" \\path\x07"),
            "line 1 \\\"quoted\\\" \\\\path"
        );
    }
}
