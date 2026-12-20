//! Automatic Linear ticket pickup: continually watches repositories that have
//! Linear auto-pickup enabled, claims "Available" tickets up to each
//! repository's concurrency limit (transitioning them to "In Progress" so
//! nothing else picks them up twice), creates worktrees for them, and launches
//! agents to work on them until completion.
//!
//! Also provides cached loading of Linear teams and workflow states for
//! Repository Settings. All Linear HTTP calls, Git/Jujutsu commands, and agent
//! launches run off the main thread.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui_kit::Context;
use tempest_control::service::{Caller, Control};
use tempest_control::types::LaunchAgentParams;
use tempest_core::config::{LinearRepoConfig, Paths, write_atomic_private_under};
use tempest_core::fan_out::reserve_agent_slots;
use tempest_core::issue::{IssueDetail, IssueLinkStore, IssueSource, auto_pickup_agent_prompt};
use tempest_core::pane::{Pane, PaneNode, PaneTab, default_worktree_tab};
use tempest_core::time::now_ms;
use tempest_core::types::{AgentKind, PaneTabKind};
use tempest_core::worktree::{SourceRepo, Worktree};
use tempest_linear::{ClaimOutcome, Error as LinearError, TeamWithStates};

use super::core::AppCore;

/// How often the loop checks whether any repository is due for a Linear poll.
const TICK: Duration = Duration::from_secs(5);
/// Minimum interval between automatic polls of the same repository.
const POLL_INTERVAL: Duration = Duration::from_secs(60);
/// How long a ticket whose worktree creation failed is skipped before retrying.
const FAILURE_COOLDOWN: Duration = Duration::from_secs(5 * 60);

/// Live status of automatic Linear ticket pickup for one repository.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct RepoPickupStatus {
    pub last_checked_ms: Option<u64>,
    pub last_error: Option<String>,
    pub last_picked_up: Option<String>,
    /// Why pickup is holding back although the repository has room, such as
    /// the global limit on active agents being reached. Not an error.
    pub waiting: Option<String>,
    pub active_count: usize,
    pub max_concurrent: usize,
}

/// Process-wide state for automatic Linear ticket pickup and team/state lookup.
pub(super) struct LinearAutoState {
    /// Unique ID for this Tempest process, written into Linear claim attachments
    /// so competing machines can tell whose claim survived.
    pub instance_id: String,
    /// How long to wait after writing a Linear claim attachment before verifying
    /// it was not overwritten by another Tempest instance.
    pub claim_verify_delay: Duration,
    /// Repository paths with a poll/pickup task currently running off the main thread.
    pub in_flight_repos: HashSet<String>,
    /// Global agent slots reserved by each currently running repository poll so
    /// concurrent repositories never spend the same free global capacity.
    pub in_flight_slots: HashMap<String, usize>,
    /// Per-repository cancellation flag signaled when repository settings change
    /// so an in-flight batch stops before claiming more tickets.
    pub in_flight_cancel: HashMap<String, Arc<AtomicBool>>,
    /// Uppercase issue identifiers currently being claimed by any repository
    /// worker in this Tempest process, preventing overlapping repositories from
    /// picking up the same ticket concurrently.
    pub in_process_claims: Arc<parking_lot::Mutex<HashSet<String>>>,
    /// Last time each repository was polled.
    pub last_poll: HashMap<String, Instant>,
    /// Repositories scheduled to poll on the next tick (e.g. after archive or settings save).
    pub due_now: HashSet<String>,
    /// Per-repository status shown in Settings → Linear and the sidebar.
    pub status: HashMap<String, RepoPickupStatus>,
    /// `(repo_path, uppercase_issue_id)` on cooldown after a local creation or
    /// per-team workflow state failure.
    pub cooldowns: HashMap<(String, String), (Instant, String)>,
    /// Uppercase issue identifiers already picked up when `move_to_in_progress` is off,
    /// shared across repositories and cleared when a ticket is transitioned to Done.
    pub locally_claimed: Arc<parking_lot::Mutex<HashSet<String>>>,
    /// Temporarily pause automatic pickup across all repositories.
    pub paused: bool,
    /// Shared pause signal read by in-flight workers before each ticket claim.
    pub paused_flag: Arc<AtomicBool>,
    /// Cached Linear teams and their workflow states for Repository Settings.
    pub teams: Option<Result<Vec<TeamWithStates>, String>>,
    /// Whether a team/state fetch is currently in flight.
    pub teams_loading: bool,
    /// Repositories whose durable pending-launch store has been checked at least
    /// once since startup so crashed worktrees recover even at capacity.
    pub recovered_on_startup: HashSet<String>,
    /// Repositories known to still have unlaunched worktrees in
    /// `linear-pending-launches.json` waiting for a retry or agent slot.
    pub has_pending_launches: HashSet<String>,
    /// Repositories with a background `repo-settings.json` save in flight from
    /// the sidebar auto-pickup toggle.
    pub saving_auto_pickup: HashSet<String>,
    /// Latest desired `auto_pickup` value queued while a save is already in
    /// flight for that repository.
    pub pending_auto_pickup_save: HashMap<String, bool>,
}

/// Sidebar toggle state for a repository's automatic Linear ticket pickup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LinearAutoToggleState {
    /// Automatic pickup has never been configured for this repository.
    Unconfigured,
    /// Configured, currently turned off for this repository.
    Disabled,
    /// Configured and turned on for this repository.
    Enabled { globally_paused: bool, has_error: bool },
}

impl Default for LinearAutoState {
    fn default() -> Self {
        Self {
            instance_id: uuid::Uuid::new_v4().to_string(),
            #[cfg(not(test))]
            claim_verify_delay: tempest_linear::DEFAULT_CLAIM_VERIFY_DELAY,
            #[cfg(test)]
            claim_verify_delay: Duration::ZERO,
            in_flight_repos: HashSet::new(),
            in_flight_slots: HashMap::new(),
            in_flight_cancel: HashMap::new(),
            in_process_claims: Arc::new(parking_lot::Mutex::new(HashSet::new())),
            last_poll: HashMap::new(),
            due_now: HashSet::new(),
            status: HashMap::new(),
            cooldowns: HashMap::new(),
            locally_claimed: Arc::new(parking_lot::Mutex::new(HashSet::new())),
            paused: false,
            paused_flag: Arc::new(AtomicBool::new(false)),
            teams: None,
            teams_loading: false,
            recovered_on_startup: HashSet::new(),
            has_pending_launches: HashSet::new(),
            saving_auto_pickup: HashSet::new(),
            pending_auto_pickup_save: HashMap::new(),
        }
    }
}

/// What Settings → Linear shows while the global limit on active agents
/// keeps pickup from starting another agent.
fn agent_cap_wait_message(active: usize, cap: usize) -> String {
    format!(
        "Waiting for a free agent slot: {active} of {cap} allowed agents are active. Idle agents don't count; maxConcurrentAgents in config.json sets the limit."
    )
}

/// Durable record of a newly created Linear worktree whose agent has not yet
/// finished launching. Persisted to `linear-pending-launches.json` so a crash
/// or restart between `create_worktree_from_issue` and `control.launch` resumes
/// the agent instead of stranding a pickup slot.
#[derive(Clone, Debug)]
struct PendingLinearLaunch {
    repo_id: String,
    repo_path: String,
    worktree_path: String,
    issue_label: String,
    issue_title: String,
    agent_kind: AgentKind,
    prompt: String,
}

impl PendingLinearLaunch {
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "repoId": self.repo_id,
            "repoPath": self.repo_path,
            "worktreePath": self.worktree_path,
            "issueLabel": self.issue_label,
            "issueTitle": self.issue_title,
            "agentKind": self.agent_kind,
            "prompt": self.prompt,
        })
    }

    fn from_json(v: &serde_json::Value) -> Option<Self> {
        Some(Self {
            repo_id: v["repoId"].as_str()?.to_owned(),
            repo_path: v["repoPath"].as_str()?.to_owned(),
            worktree_path: v["worktreePath"].as_str()?.to_owned(),
            issue_label: v["issueLabel"].as_str()?.to_owned(),
            issue_title: v["issueTitle"].as_str()?.to_owned(),
            agent_kind: serde_json::from_value(v["agentKind"].clone()).ok()?,
            prompt: v["prompt"].as_str()?.to_owned(),
        })
    }
}

static PENDING_LAUNCH_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

const PENDING_LAUNCHES_FILE: &str = "linear-pending-launches.json";

fn pending_launches_path(paths: &Paths) -> PathBuf {
    paths.root().join(PENDING_LAUNCHES_FILE)
}

fn load_pending_launches_unlocked(paths: &Paths) -> BTreeMap<String, PendingLinearLaunch> {
    let path = pending_launches_path(paths);
    let Ok(bytes) = std::fs::read(&path) else {
        return BTreeMap::new();
    };
    let Ok(serde_json::Value::Object(entries)) = serde_json::from_slice(&bytes) else {
        return BTreeMap::new();
    };
    entries
        .into_iter()
        .filter_map(|(k, v)| Some((k, PendingLinearLaunch::from_json(&v)?)))
        .collect()
}

fn load_pending_launches(paths: &Paths) -> BTreeMap<String, PendingLinearLaunch> {
    let _guard = PENDING_LAUNCH_LOCK.lock();
    load_pending_launches_unlocked(paths)
}

fn update_pending_launches(
    paths: &Paths,
    f: impl FnOnce(&mut BTreeMap<String, PendingLinearLaunch>),
) {
    let _guard = PENDING_LAUNCH_LOCK.lock();
    let mut map = load_pending_launches_unlocked(paths);
    f(&mut map);
    let path = pending_launches_path(paths);
    if map.is_empty() {
        let _ = std::fs::remove_file(&path);
    } else {
        let obj: serde_json::Map<String, serde_json::Value> =
            map.into_iter().map(|(k, v)| (k, v.to_json())).collect();
        if let Ok(bytes) = serde_json::to_vec_pretty(&serde_json::Value::Object(obj)) {
            let _ = write_atomic_private_under(paths.root(), &[], PENDING_LAUNCHES_FILE, &bytes);
        }
    }
}

/// Pick a worktree directory name and local branch name for `detail` that do
/// not collide with any existing worktree or retained local branch (e.g. when a
/// ticket is reopened after an archive that kept its Git branch).
fn unique_issue_names(
    detail: &IssueDetail,
    existing_worktree_names: &HashSet<String>,
    existing_local_branches: &HashSet<String>,
) -> (String, String) {
    let base_wt = detail.worktree_name();
    let base_branch = detail.branch_name();
    let free = |wt: &str, branch: &str| {
        !existing_worktree_names.contains(&wt.to_ascii_lowercase())
            && !existing_local_branches.contains(&branch.to_ascii_lowercase())
    };
    if free(&base_wt, &base_branch) {
        return (base_wt, base_branch);
    }
    for n in 2..1000 {
        let wt = format!("{base_wt}-{n}");
        let branch = format!("{base_branch}-{n}");
        if free(&wt, &branch) {
            return (wt, branch);
        }
    }
    let suffix = &uuid::Uuid::new_v4().simple().to_string()[..8];
    (format!("{base_wt}-{suffix}"), format!("{base_branch}-{suffix}"))
}

/// Best-effort rollback of a Linear claim when local worktree creation or
/// agent launch fails. Returns any rollback failure messages so callers surface
/// incomplete compensation rather than silently leaving a ticket In Progress.
fn rollback_linear_claim(
    linear_client: &tempest_linear::LinearClient,
    issue_id: &str,
    previous_state_id: Option<&str>,
    claim_attachment_id: Option<&str>,
) -> Vec<String> {
    let mut errors = Vec::new();
    if let Some(prev_state_id) = previous_state_id
        && let Err(err) = linear_client.update_issue_state(issue_id, prev_state_id)
    {
        errors.push(format!("could not restore previous Linear status: {err}"));
    }
    if let Some(att_id) = claim_attachment_id
        && let Err(err) = linear_client.delete_attachment(att_id)
    {
        errors.push(format!("could not remove Linear claim marker: {err}"));
    }
    errors
}

fn append_rollback_errors(base: String, rollback_errors: Vec<String>) -> String {
    if rollback_errors.is_empty() {
        base
    } else {
        format!(
            "{base} (rollback incomplete: {}; ticket may still be In Progress in Linear)",
            rollback_errors.join("; ")
        )
    }
}

/// RAII guard that releases an issue identifier from `in_process_claims` when dropped.
struct InProcessClaimGuard {
    claims: Arc<parking_lot::Mutex<HashSet<String>>>,
    id: String,
}

impl Drop for InProcessClaimGuard {
    fn drop(&mut self) {
        self.claims.lock().remove(&self.id);
    }
}

struct PickedUpTicket {
    worktree: Worktree,
    detail: IssueDetail,
    tab: PaneTab,
    first_prompt: Option<String>,
    warning: Option<String>,
}

struct RecoveredLaunch {
    worktree_path: String,
    issue_label: String,
    issue_title: String,
    tab: PaneTab,
    first_prompt: Option<String>,
}

struct PollOutcome {
    repo_id: String,
    repo_path: String,
    repo_name: String,
    move_to_in_progress: bool,
    picked: Vec<PickedUpTicket>,
    recovered: Vec<RecoveredLaunch>,
    has_remaining_pending: bool,
    worktrees: Option<Vec<Worktree>>,
    failed_issues: Vec<(String, String)>,
    error: Option<String>,
    /// Set when the global agent limit stopped this poll from picking up more.
    waiting: Option<String>,
}

impl AppCore {
    /// Start the process-wide background loop for automatic Linear ticket pickup.
    pub(super) fn start_linear_auto(&mut self, cx: &mut Context<Self>) {
        if !self.live {
            return;
        }
        let task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(TICK).await;
                if this.update(cx, |this, cx| this.poll_linear_auto(cx)).is_err() {
                    break;
                }
            }
        });
        self._tasks.push(task);
    }

    /// Fetch Linear teams and their workflow states off the main thread for
    /// Repository Settings status pickers.
    pub(super) fn load_linear_teams(&mut self, cx: &mut Context<Self>) {
        if self.linear_auto.teams_loading {
            return;
        }
        self.linear_auto.teams_loading = true;
        let client = self.linear.client().clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { client.list_teams().map_err(|err| err.to_string()) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.linear_auto.teams_loading = false;
                this.linear_auto.teams = Some(result);
                cx.notify();
            });
        })
        .detach();
    }

    /// Uppercase identifiers of Linear issues currently linked to worktrees of `repo_id`.
    pub(super) fn active_linear_identifiers(&self, repo_id: &str) -> HashSet<String> {
        self.worktrees
            .get(repo_id)
            .into_iter()
            .flatten()
            .filter_map(|wt| self.issue_links.get(&wt.path))
            .filter(|link| link.source == IssueSource::Linear)
            .filter_map(|link| link.identifier.as_ref().map(|id| id.to_ascii_uppercase()))
            .collect()
    }

    /// Pause or resume automatic Linear ticket pickup across all repositories.
    pub(super) fn set_linear_auto_paused(&mut self, paused: bool, cx: &mut Context<Self>) {
        self.linear_auto.paused = paused;
        self.linear_auto.paused_flag.store(paused, Ordering::SeqCst);
        if !paused {
            for repo in self.repos.clone() {
                if self
                    .repo_settings
                    .get(&repo.path)
                    .and_then(|s| s.linear.as_ref())
                    .is_some_and(LinearRepoConfig::is_auto_pickup_enabled)
                {
                    self.linear_auto.due_now.insert(repo.path);
                }
            }
            self.poll_linear_auto(cx);
        }
        cx.notify();
    }

    /// Sidebar toggle state for `repo_path`'s automatic Linear ticket pickup.
    pub(super) fn linear_auto_toggle_state(&self, repo_path: &str) -> LinearAutoToggleState {
        let Some(cfg) = self.repo_settings.get(repo_path).and_then(|s| s.linear.as_ref()) else {
            return LinearAutoToggleState::Unconfigured;
        };
        if cfg.is_auto_pickup_enabled() {
            let has_error = self
                .linear_auto
                .status
                .get(repo_path)
                .and_then(|s| s.last_error.as_ref())
                .is_some();
            LinearAutoToggleState::Enabled { globally_paused: self.linear_auto.paused, has_error }
        } else if cfg.is_auto_pickup_configured() {
            LinearAutoToggleState::Disabled
        } else {
            LinearAutoToggleState::Unconfigured
        }
    }

    /// Enable or disable automatic Linear ticket pickup for one repository and
    /// persist the change to `repo-settings.json` off the main thread.
    pub(super) fn set_repo_linear_auto_pickup(
        &mut self,
        repo_path: String,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let mut settings = self.repo_settings.get(&repo_path).cloned().unwrap_or_default();
        let mut linear = settings.linear.take().unwrap_or_default();
        linear.auto_pickup = Some(enabled);
        linear.validate()?;
        settings.linear = linear.normalized();
        self.repo_settings.insert(repo_path.clone(), settings);

        self.cancel_linear_pickup_for_repo(&repo_path);
        if !enabled {
            self.linear_auto.due_now.remove(&repo_path);
        }
        self.trigger_linear_pickup_for_repo(&repo_path, true, cx);
        cx.notify();

        self.persist_repo_linear_auto_pickup(repo_path, enabled, cx);
        Ok(())
    }

    fn persist_repo_linear_auto_pickup(
        &mut self,
        repo_path: String,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        if self.linear_auto.saving_auto_pickup.contains(&repo_path) {
            self.linear_auto.pending_auto_pickup_save.insert(repo_path, enabled);
            return;
        }
        let Some(manager) = self.manager.clone() else {
            return;
        };
        self.linear_auto.saving_auto_pickup.insert(repo_path.clone());
        cx.spawn(async move |this, cx| {
            let path = repo_path.clone();
            let saved = cx
                .background_executor()
                .spawn(async move {
                    let mut manager = manager.lock();
                    let previous = manager.repo_settings(&path);
                    let mut latest = previous.clone();
                    let mut linear = latest.linear.take().unwrap_or_default();
                    linear.auto_pickup = Some(enabled);
                    if let Err(err) = linear.validate() {
                        return Err((err, previous));
                    }
                    latest.linear = linear.normalized();
                    manager
                        .save_repo_settings(&path, &latest)
                        .map(|()| latest)
                        .map_err(|err| (err.to_string(), previous))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.linear_auto.saving_auto_pickup.remove(&repo_path);
                if let Some(next_enabled) =
                    this.linear_auto.pending_auto_pickup_save.remove(&repo_path)
                {
                    this.persist_repo_linear_auto_pickup(repo_path, next_enabled, cx);
                    return;
                }
                match saved {
                    Ok(kept) => {
                        let was_enabled = this
                            .repo_settings
                            .get(&repo_path)
                            .and_then(|s| s.linear.as_ref())
                            .is_some_and(LinearRepoConfig::is_auto_pickup_enabled);
                        let now_enabled = kept
                            .linear
                            .as_ref()
                            .is_some_and(LinearRepoConfig::is_auto_pickup_enabled);
                        this.repo_settings.insert(repo_path.clone(), kept);
                        if was_enabled != now_enabled {
                            this.cancel_linear_pickup_for_repo(&repo_path);
                            if !now_enabled {
                                this.linear_auto.due_now.remove(&repo_path);
                            }
                            this.trigger_linear_pickup_for_repo(&repo_path, true, cx);
                        }
                        cx.notify();
                    }
                    Err((error, previous)) => {
                        let entry = this.repo_settings.entry(repo_path.clone()).or_default();
                        let mut linear = entry.linear.take().unwrap_or_default();
                        linear.auto_pickup = previous.linear.and_then(|l| l.auto_pickup);
                        entry.linear = linear.normalized();
                        this.cancel_linear_pickup_for_repo(&repo_path);
                        this.trigger_linear_pickup_for_repo(&repo_path, true, cx);
                        this.show_notice(
                            format!("Could not save repository settings: {error}"),
                            cx,
                        );
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// Forget a ticket from `locally_claimed` once Linear has transitioned it
    /// to a completed/terminal state on archive so an intentionally reopened
    /// ticket can be picked up again.
    pub(super) fn clear_local_linear_claim(&self, identifier: &str) {
        self.linear_auto.locally_claimed.lock().remove(&identifier.to_ascii_uppercase());
    }

    /// Stop any in-flight pickup batch for `repo_path` before it claims another
    /// ticket (e.g. when its Repository Settings change).
    pub(super) fn cancel_linear_pickup_for_repo(&mut self, repo_path: &str) {
        if let Some(flag) = self.linear_auto.in_flight_cancel.get(repo_path) {
            flag.store(true, Ordering::SeqCst);
        }
    }

    /// Trigger an immediate Linear check for `repo_path` (e.g. after archiving a
    /// worktree, saving Repository Settings, or clicking "Check Now").
    /// When `clear_cooldowns` is true, failed-ticket cooldowns and prior errors
    /// for `repo_path` only are cleared first.
    pub(super) fn trigger_linear_pickup_for_repo(
        &mut self,
        repo_path: &str,
        clear_cooldowns: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(repo) = self.repos.iter().find(|r| r.path == repo_path).cloned() else {
            return;
        };
        let Some(cfg) = self
            .repo_settings
            .get(&repo.path)
            .and_then(|s| s.linear.clone())
            .filter(|c| c.is_auto_pickup_enabled())
        else {
            self.linear_auto.status.remove(repo_path);
            return;
        };
        if self.linear_auto.paused {
            return;
        }
        if clear_cooldowns {
            self.linear_auto.cooldowns.retain(|(path, _), _| path != repo_path);
            if let Some(status) = self.linear_auto.status.get_mut(repo_path) {
                status.last_error = None;
            }
        }
        if self.linear_auto.in_flight_repos.contains(&repo.path) {
            self.linear_auto.due_now.insert(repo.path);
            return;
        }
        self.poll_linear_repo(repo, cfg, cx);
    }

    /// Poll every enabled repository that is due.
    pub(super) fn poll_linear_auto(&mut self, cx: &mut Context<Self>) {
        if self.linear_auto.paused {
            return;
        }
        let now = Instant::now();
        self.linear_auto
            .cooldowns
            .retain(|_, (since, _)| now.saturating_duration_since(*since) < FAILURE_COOLDOWN);

        let repos = self.repos.clone();
        let active_paths: HashSet<String> = repos.iter().map(|r| r.path.clone()).collect();
        self.linear_auto.status.retain(|path, _| active_paths.contains(path));

        for repo in repos {
            let cfg = self.repo_settings.get(&repo.path).and_then(|s| s.linear.clone());
            let Some(cfg) = cfg.filter(LinearRepoConfig::is_auto_pickup_enabled) else {
                self.linear_auto.status.remove(&repo.path);
                continue;
            };
            // Leave `due_now` intact while a batch is already running so
            // completion sees the queued recheck request.
            if self.linear_auto.in_flight_repos.contains(&repo.path) {
                continue;
            }
            let forced = self.linear_auto.due_now.remove(&repo.path);
            let elapsed_due = self
                .linear_auto
                .last_poll
                .get(&repo.path)
                .is_none_or(|last| now.saturating_duration_since(*last) >= POLL_INTERVAL);
            if forced || elapsed_due {
                self.poll_linear_repo(repo, cfg, cx);
            }
        }
    }

    /// Poll Linear for one repository and pick up available tickets up to its
    /// configured concurrency cap.
    pub(super) fn poll_linear_repo(
        &mut self,
        repo: SourceRepo,
        linear_cfg: LinearRepoConfig,
        cx: &mut Context<Self>,
    ) {
        if self.linear_auto.in_flight_repos.contains(&repo.path) {
            return;
        }
        let Some(manager) = self.manager.clone() else {
            return;
        };
        let active_links = self.active_linear_identifiers(&repo.id);
        let max_concurrent = linear_cfg.effective_max_concurrent();
        let global_cap =
            tempest_core::fan_out::effective_agent_cap(self.config.max_concurrent_agents);
        let active_agents = self.active_agent_count();
        {
            let status = self.linear_auto.status.entry(repo.path.clone()).or_default();
            status.active_count = active_links.len();
            status.max_concurrent = max_concurrent;
        }

        let needs_pending_check = !self.linear_auto.recovered_on_startup.contains(&repo.path)
            || self.linear_auto.has_pending_launches.contains(&repo.path);

        if let Err(err) = linear_cfg.validate() {
            let status = self.linear_auto.status.entry(repo.path.clone()).or_default();
            let changed = status.last_error.as_deref() != Some(err.as_str());
            status.last_error = Some(err.clone());
            status.last_checked_ms = Some(now_ms());
            self.linear_auto.last_poll.insert(repo.path, Instant::now());
            if changed {
                self.show_notice(format!("Linear auto-pickup for {}: {err}", repo.name), cx);
            }
            cx.notify();
            return;
        }

        if active_links.len() >= max_concurrent && !needs_pending_check {
            let status = self.linear_auto.status.entry(repo.path.clone()).or_default();
            status.last_checked_ms = Some(now_ms());
            status.last_error = None;
            status.waiting = None;
            self.linear_auto.last_poll.insert(repo.path, Instant::now());
            return;
        }

        if self.live && self.host.is_none() {
            let err =
                "Automatic Linear ticket pickup requires herdr-core (hc) so agents can run in the background."
                    .to_owned();
            let status = self.linear_auto.status.entry(repo.path.clone()).or_default();
            let changed = status.last_error.as_deref() != Some(err.as_str());
            status.last_error = Some(err.clone());
            status.last_checked_ms = Some(now_ms());
            self.linear_auto.last_poll.insert(repo.path, Instant::now());
            if changed {
                self.show_notice(err, cx);
            }
            cx.notify();
            return;
        }

        let reserved_by_others: usize = self.linear_auto.in_flight_slots.values().sum();
        let global_room =
            global_cap.saturating_sub(active_agents.saturating_add(reserved_by_others));
        let repo_room = max_concurrent.saturating_sub(active_links.len());
        let slots = repo_room.min(global_room);
        // The global limit on active agents, not this repository's own cap,
        // is what keeps pickup from starting another agent.
        let cap_wait = (repo_room > 0 && global_room == 0).then(|| {
            agent_cap_wait_message(active_agents.saturating_add(reserved_by_others), global_cap)
        });
        if slots == 0 {
            if repo_room > 0 && reserved_by_others > 0 && active_agents < global_cap {
                // Blocked only because another repository's in-flight poll
                // reserved the remaining global slot(s). Queue this repository
                // to run as soon as that poll releases its unused reservation
                // instead of stamping `last_poll` and starving it for a minute.
                self.linear_auto.due_now.insert(repo.path);
                return;
            }
            if !needs_pending_check {
                let status = self.linear_auto.status.entry(repo.path.clone()).or_default();
                status.last_checked_ms = Some(now_ms());
                let changed = status.waiting != cap_wait;
                status.waiting = cap_wait;
                self.linear_auto.last_poll.insert(repo.path, Instant::now());
                if changed {
                    cx.notify();
                }
                return;
            }
        }

        let agent_kind = linear_cfg.agent.unwrap_or_else(|| {
            self.config.default_pane_kind.and_then(agent_kind_for_pane).unwrap_or(AgentKind::Claude)
        });

        let now = Instant::now();
        let cooldown_ids: HashSet<String> = self
            .linear_auto
            .cooldowns
            .iter()
            .filter(|((path, _), (since, _))| {
                path == &repo.path && now.saturating_duration_since(*since) < FAILURE_COOLDOWN
            })
            .map(|((_, id), _)| id.clone())
            .collect();
        let locally_claimed = self.linear_auto.locally_claimed.clone();
        let in_process_claims = self.linear_auto.in_process_claims.clone();
        let instance_id = self.linear_auto.instance_id.clone();
        let claim_verify_delay = self.linear_auto.claim_verify_delay;
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let paused_flag = self.linear_auto.paused_flag.clone();
        let max_concurrent_agents = self.config.max_concurrent_agents;
        let global_extra_prompt = self.config.linear_auto_pickup_instructions.clone();

        self.linear_auto.in_flight_repos.insert(repo.path.clone());
        self.linear_auto.in_flight_slots.insert(repo.path.clone(), slots);
        self.linear_auto.in_flight_cancel.insert(repo.path.clone(), cancel_flag.clone());
        self.linear_auto.last_poll.insert(repo.path.clone(), now);

        let linear_client = self.linear.client().clone();
        let host = self.host.clone();
        let paths = self.paths.clone();
        let hook_binary = self.hook_binary.clone();

        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let move_to_in_progress = linear_cfg.should_move_to_in_progress();
                    let available_status = linear_cfg.effective_available_status().to_owned();
                    let in_progress_status = linear_cfg.effective_in_progress_status().to_owned();
                    let request_pr = linear_cfg.should_request_pr();
                    let extra_prompt = linear_cfg.extra_prompt.clone();
                    let mcp_binary = hook_binary
                        .as_deref()
                        .and_then(|hook| Some(hook.parent()?.join("tempest")))
                        .filter(|p| p.is_file());

                    let mut failed_issues = Vec::new();
                    let mut recovered = Vec::new();
                    let mut has_remaining_pending = false;

                    // Recover any worktrees created before a crash/restart whose
                    // agent launch never completed (`linear-pending-launches.json`).
                    let pending_for_repo: Vec<PendingLinearLaunch> = load_pending_launches(&paths)
                        .into_values()
                        .filter(|entry| entry.repo_path == repo.path)
                        .collect();
                    for entry in pending_for_repo {
                        if !Path::new(&entry.worktree_path).exists() {
                            update_pending_launches(&paths, |map| {
                                map.remove(&entry.worktree_path);
                            });
                            continue;
                        }
                        if let Some(session_host) = &host {
                            let caller = Caller {
                                agent_id: None,
                                worktree_path: Some(entry.worktree_path.clone()),
                                cwd: entry.worktree_path.clone(),
                                hc_terminal: None,
                                host: None,
                            };
                            let mut control = Control::new(
                                session_host.client().clone(),
                                paths.clone(),
                                caller,
                            );
                            control.hook_binary = hook_binary.clone();
                            control.mcp_binary = mcp_binary.clone();
                            control.mcp_hint = mcp_binary.is_some();
                            match control.has_live_local_agent_in_worktree(&entry.worktree_path) {
                                Ok(true) => {
                                    update_pending_launches(&paths, |map| {
                                        map.remove(&entry.worktree_path);
                                    });
                                    continue;
                                }
                                Err(err) => {
                                    has_remaining_pending = true;
                                    failed_issues.push((
                                        entry.issue_label.to_ascii_uppercase(),
                                        format!("Could not verify pending agent: {}", err.message),
                                    ));
                                    continue;
                                }
                                Ok(false) => {}
                            }
                            let client_for_cap = session_host.client().clone();
                            let paths_for_cap = paths.clone();
                            let repo_path_for_cap = repo.path.clone();
                            let Ok(mut res) = reserve_agent_slots(
                                &paths,
                                1,
                                max_concurrent_agents,
                                move || {
                                    let caller = Caller {
                                        agent_id: None,
                                        worktree_path: None,
                                        cwd: repo_path_for_cap.clone(),
                                        hc_terminal: None,
                                        host: None,
                                    };
                                    let control = Control::new(
                                        client_for_cap.clone(),
                                        paths_for_cap.clone(),
                                        caller,
                                    );
                                    control.active_agent_count().map_err(|err| err.message)
                                },
                            ) else {
                                has_remaining_pending = true;
                                continue;
                            };
                            match control.launch(LaunchAgentParams {
                                agent: Some(entry.agent_kind),
                                prompt: Some(entry.prompt.clone()),
                                worktree: Some(entry.worktree_path.clone()),
                                cwd_fallback: None,
                                model: None,
                                effort: None,
                                plan_mode: false,
                                label: None,
                                focus: false,
                                from_agent_id: None,
                                no_header: true,
                                ..Default::default()
                            }) {
                                Ok(launched) => {
                                    res.consume_one();
                                    update_pending_launches(&paths, |map| {
                                        map.remove(&entry.worktree_path);
                                    });
                                    let mut tab = default_worktree_tab(Some(
                                        entry.agent_kind.to_pane_tab_kind(),
                                    ));
                                    tab.terminal_id = Some(launched.id);
                                    tab.reattach = true;
                                    recovered.push(RecoveredLaunch {
                                        worktree_path: entry.worktree_path,
                                        issue_label: entry.issue_label,
                                        issue_title: entry.issue_title,
                                        tab,
                                        first_prompt: None,
                                    });
                                }
                                Err(err) => {
                                    has_remaining_pending = true;
                                    failed_issues.push((
                                        entry.issue_label.to_ascii_uppercase(),
                                        format!("Could not resume pending agent: {}", err.message),
                                    ));
                                }
                            }
                        } else {
                            // Test harness (`live == false`): seed the recovered tab
                            // and clear the durable pending entry.
                            update_pending_launches(&paths, |map| {
                                map.remove(&entry.worktree_path);
                            });
                            let tab =
                                default_worktree_tab(Some(entry.agent_kind.to_pane_tab_kind()));
                            recovered.push(RecoveredLaunch {
                                worktree_path: entry.worktree_path,
                                issue_label: entry.issue_label,
                                issue_title: entry.issue_title,
                                tab,
                                first_prompt: Some(entry.prompt),
                            });
                        }
                    }

                    // If we only ran to check/recover pending launches (repository
                    // already at capacity or global cap full), skip polling Linear.
                    if slots == 0 {
                        return PollOutcome {
                            repo_id: repo.id,
                            repo_path: repo.path,
                            repo_name: repo.name,
                            move_to_in_progress,
                            picked: Vec::new(),
                            recovered,
                            has_remaining_pending,
                            worktrees: None,
                            failed_issues,
                            error: None,
                            waiting: cap_wait,
                        };
                    }

                    let candidates = match linear_client.find_available_issues(&linear_cfg) {
                        Ok(issues) => issues,
                        Err(LinearError::NotConnected) => {
                            return PollOutcome {
                                repo_id: repo.id,
                                repo_path: repo.path,
                                repo_name: repo.name,
                                move_to_in_progress,
                                picked: Vec::new(),
                                recovered,
                                has_remaining_pending,
                                worktrees: None,
                                failed_issues,
                                error: Some(
                                    "Not connected to Linear. Connect in Settings → Linear."
                                        .to_owned(),
                                ),
                                waiting: None,
                            };
                        }
                        Err(err) => {
                            return PollOutcome {
                                repo_id: repo.id,
                                repo_path: repo.path,
                                repo_name: repo.name,
                                move_to_in_progress,
                                picked: Vec::new(),
                                recovered,
                                has_remaining_pending,
                                worktrees: None,
                                failed_issues,
                                error: Some(err.to_string()),
                                waiting: None,
                            };
                        }
                    };

                    // Helper to collect live Linear links from `issue-links.json`,
                    // keyed by canonicalized path and ignoring stale links whose
                    // worktree directories were deleted outside Tempest.
                    let canon = |p: &str| {
                        std::fs::canonicalize(p).unwrap_or_else(|_| std::path::PathBuf::from(p))
                    };
                    let load_live_disk_links = || -> HashMap<std::path::PathBuf, String> {
                        IssueLinkStore::load(&paths)
                            .all()
                            .iter()
                            .filter(|(wt_path, link)| {
                                link.source == IssueSource::Linear && Path::new(wt_path).exists()
                            })
                            .filter_map(|(wt_path, link)| {
                                Some((
                                    canon(wt_path),
                                    link.identifier.as_ref()?.to_ascii_uppercase(),
                                ))
                            })
                            .collect()
                    };

                    let mut known_ids = active_links;
                    for id in load_live_disk_links().values() {
                        known_ids.insert(id.clone());
                    }

                    let mut picked = Vec::new();
                    let mut bad_teams: HashSet<String> = HashSet::new();
                    let mut fatal_error = None;
                    let mut cap_wait = None;

                    for candidate in candidates {
                        if picked.len() >= slots
                            || cancel_flag.load(Ordering::SeqCst)
                            || paused_flag.load(Ordering::SeqCst)
                        {
                            break;
                        }
                        let team_upper = candidate.team.key.to_ascii_uppercase();
                        if bad_teams.contains(&team_upper) {
                            continue;
                        }
                        let id_upper = candidate.identifier.to_ascii_uppercase();
                        if known_ids.contains(&id_upper) || cooldown_ids.contains(&id_upper) {
                            continue;
                        }

                        // Atomically claim this identifier across all repositories
                        // in this Tempest process (and check `locally_claimed`
                        // under lock when In Progress transitions are disabled).
                        let _in_process_guard = {
                            if !move_to_in_progress
                                && locally_claimed.lock().contains(&id_upper)
                            {
                                continue;
                            }
                            let mut active_claims = in_process_claims.lock();
                            if !active_claims.insert(id_upper.clone()) {
                                continue;
                            }
                            InProcessClaimGuard {
                                claims: in_process_claims.clone(),
                                id: id_upper.clone(),
                            }
                        };

                        // Re-check this repository's live worktree count on disk so
                        // worktrees created concurrently via CLI/MCP or manually
                        // never push automatic pickup over `max_concurrent`.
                        let live_links = load_live_disk_links();
                        for id in live_links.values() {
                            known_ids.insert(id.clone());
                        }
                        if known_ids.contains(&id_upper) {
                            continue;
                        }
                        let repo_active_count = {
                            let mgr = manager.lock();
                            let wts = mgr.current_worktrees(&repo.id);
                            wts.iter().filter(|wt| live_links.contains_key(&canon(&wt.path))).count()
                        };
                        if repo_active_count >= max_concurrent {
                            break;
                        }

                        // In live mode, reserve a cross-process global agent slot
                        // before claiming in Linear so concurrent Fan-Out or CLI
                        // launches cannot exceed `max_concurrent_agents`.
                        let mut slot_reservation = if let Some(session_host) = &host {
                            let client = session_host.client().clone();
                            let paths_clone = paths.clone();
                            let repo_path_clone = repo.path.clone();
                            match reserve_agent_slots(
                                &paths,
                                1,
                                max_concurrent_agents,
                                move || {
                                    let caller = Caller {
                                        agent_id: None,
                                        worktree_path: None,
                                        cwd: repo_path_clone.clone(),
                                        hc_terminal: None,
                                        host: None,
                                    };
                                    let control = Control::new(
                                        client.clone(),
                                        paths_clone.clone(),
                                        caller,
                                    );
                                    control.active_agent_count().map_err(|err| err.message)
                                },
                            ) {
                                Ok(guard) => Some(guard),
                                Err(tempest_core::fan_out::FanOutError::GlobalCapExceeded {
                                    running,
                                    cap,
                                    ..
                                }) => {
                                    cap_wait = Some(agent_cap_wait_message(running, cap));
                                    break;
                                }
                                Err(_) => break,
                            }
                        } else {
                            None
                        };

                        // Claim in Linear FIRST (when enabled) using our unique
                        // instance + claim ID attachment and post-write verify so
                        // competing Tempest instances never both claim the same ticket.
                        let target_status =
                            move_to_in_progress.then_some(in_progress_status.as_str());
                        let claim_id = uuid::Uuid::new_v4().to_string();
                        let (issue, previous_state_id, claim_attachment_id, comments_warning) =
                            match linear_client.claim_issue_for_worktree(
                                &candidate.identifier,
                                &available_status,
                                target_status,
                                &instance_id,
                                &claim_id,
                                claim_verify_delay,
                            ) {
                                Ok(ClaimOutcome::Claimed {
                                    issue,
                                    previous_state_id,
                                    claim_attachment_id,
                                    comments_warning,
                                }) => (
                                    *issue,
                                    previous_state_id,
                                    claim_attachment_id,
                                    comments_warning,
                                ),
                            Ok(
                                ClaimOutcome::NoLongerAvailable { .. }
                                | ClaimOutcome::ClaimedByAnother { .. }
                                | ClaimOutcome::NotFound,
                            ) => {
                                continue;
                            }
                            Err(err @ LinearError::MissingWorkflowState { .. }) => {
                                // Only this team lacks the configured status; record
                                // it and continue checking tickets from other teams.
                                bad_teams.insert(team_upper);
                                failed_issues.push((id_upper, err.to_string()));
                                continue;
                            }
                            Err(err) => {
                                // Do NOT create the worktree if transitioning to
                                // In Progress failed; otherwise the ticket would
                                // stay Available and be picked up again.
                                fatal_error = Some(err.to_string());
                                break;
                            }
                        };

                        let detail = tempest_linear::provider::detail(&issue);
                        // Re-check repository capacity under the manager lock right
                        // before creation (in case a manual/CLI/MCP worktree was
                        // created during the Linear claim & verify delay), and pick
                        // a non-colliding worktree/branch name if a previous archive
                        // kept the issue's Git branch.
                        enum CreateAttempt {
                            Created(Box<tempest_core::worktree::CreatedWorktree>),
                            AlreadyLinked,
                            CapacityFull,
                            Failed(String),
                        }
                        let attempt = {
                            let mut mgr = manager.lock();
                            let live_links_now = load_live_disk_links();
                            if live_links_now.values().any(|id| id == &id_upper) {
                                CreateAttempt::AlreadyLinked
                            } else {
                                let live_wts = mgr.current_worktrees(&repo.id);
                                let repo_active_now = live_wts
                                    .iter()
                                    .filter(|wt| live_links_now.contains_key(&canon(&wt.path)))
                                    .count();
                                if repo_active_now >= max_concurrent {
                                    CreateAttempt::CapacityFull
                                } else {
                                    let existing_wt_names: HashSet<String> = live_wts
                                        .iter()
                                        .map(|wt| wt.name.to_ascii_lowercase())
                                        .collect();
                                    let existing_local_branches: HashSet<String> = mgr
                                        .branch_options(&repo.id)
                                        .into_iter()
                                        .filter(|b| b.local)
                                        .map(|b| b.name.to_ascii_lowercase())
                                        .collect();
                                    let (wt_name, branch_name) = unique_issue_names(
                                        &detail,
                                        &existing_wt_names,
                                        &existing_local_branches,
                                    );
                                    match mgr.create_worktree_from_issue(
                                        &repo.id,
                                        Some(&wt_name),
                                        Some(&branch_name),
                                        &detail,
                                    ) {
                                        Ok(created) => CreateAttempt::Created(Box::new(created)),
                                        Err(err) => CreateAttempt::Failed(err.0),
                                    }
                                }
                            }
                        };
                        let created = match attempt {
                            CreateAttempt::Created(created) => *created,
                            CreateAttempt::AlreadyLinked => {
                                known_ids.insert(id_upper);
                                continue;
                            }
                            CreateAttempt::CapacityFull => {
                                let rb_errs = rollback_linear_claim(
                                    &linear_client,
                                    &issue.summary.id,
                                    previous_state_id.as_deref(),
                                    claim_attachment_id.as_deref(),
                                );
                                if !rb_errs.is_empty() {
                                    failed_issues.push((
                                        id_upper,
                                        append_rollback_errors(
                                            "Repository reached its concurrent ticket limit before worktree creation"
                                                .to_owned(),
                                            rb_errs,
                                        ),
                                    ));
                                }
                                break;
                            }
                            CreateAttempt::Failed(err_msg) => {
                                let rb_errs = rollback_linear_claim(
                                    &linear_client,
                                    &issue.summary.id,
                                    previous_state_id.as_deref(),
                                    claim_attachment_id.as_deref(),
                                );
                                failed_issues
                                    .push((id_upper, append_rollback_errors(err_msg, rb_errs)));
                                continue;
                            }
                        };

                        let prompt = auto_pickup_agent_prompt(
                            &detail,
                            request_pr,
                            global_extra_prompt.as_deref(),
                            extra_prompt.as_deref(),
                        );

                        let (tab, first_prompt, launch_warning) = if let Some(session_host) = &host
                        {
                            // Record the pending launch on disk before invoking
                            // herdr-core so a crash or restart before launch
                            // finishes resumes the agent on the next startup.
                            let pending_record = PendingLinearLaunch {
                                repo_id: repo.id.clone(),
                                repo_path: repo.path.clone(),
                                worktree_path: created.worktree.path.clone(),
                                issue_label: detail.label(),
                                issue_title: detail.title.clone(),
                                agent_kind,
                                prompt: prompt.clone(),
                            };
                            update_pending_launches(&paths, |map| {
                                map.insert(created.worktree.path.clone(), pending_record);
                            });

                            let caller = Caller {
                                agent_id: None,
                                worktree_path: Some(created.worktree.path.clone()),
                                cwd: created.worktree.path.clone(),
                                hc_terminal: None,
                                host: None,
                            };
                            let mut control = Control::new(
                                session_host.client().clone(),
                                paths.clone(),
                                caller,
                            );
                            control.hook_binary = hook_binary.clone();
                            control.mcp_binary = mcp_binary.clone();
                            control.mcp_hint = mcp_binary.is_some();
                            match control.launch(LaunchAgentParams {
                                agent: Some(agent_kind),
                                prompt: Some(prompt.clone()),
                                worktree: Some(created.worktree.path.clone()),
                                cwd_fallback: None,
                                model: None,
                                effort: None,
                                plan_mode: false,
                                label: None,
                                focus: false,
                                from_agent_id: None,
                                no_header: true,
                                ..Default::default()
                            }) {
                                Ok(launched) => {
                                    update_pending_launches(&paths, |map| {
                                        map.remove(&created.worktree.path);
                                    });
                                    if let Some(res) = slot_reservation.as_mut() {
                                        res.consume_one();
                                    }
                                    let mut tab = default_worktree_tab(Some(
                                        agent_kind.to_pane_tab_kind(),
                                    ));
                                    tab.terminal_id = Some(launched.id);
                                    tab.reattach = true;
                                    (tab, None, None)
                                }
                                Err(err) => {
                                    // Clean up the fresh worktree and roll back the
                                    // Linear status so a transient herdr-core error
                                    // does not permanently occupy a pickup slot.
                                    let cleaned = manager
                                        .lock()
                                        .archive_worktree(&created.worktree.id, true)
                                        .is_ok();
                                    if cleaned {
                                        update_pending_launches(&paths, |map| {
                                            map.remove(&created.worktree.path);
                                        });
                                        let rb_errs = rollback_linear_claim(
                                            &linear_client,
                                            &issue.summary.id,
                                            previous_state_id.as_deref(),
                                            claim_attachment_id.as_deref(),
                                        );
                                        failed_issues.push((
                                            id_upper,
                                            append_rollback_errors(
                                                format!("Could not start agent: {}", err.message),
                                                rb_errs,
                                            ),
                                        ));
                                        continue;
                                    }
                                    has_remaining_pending = true;
                                    let tab =
                                        default_worktree_tab(Some(agent_kind.to_pane_tab_kind()));
                                    (
                                        tab,
                                        Some(prompt),
                                        Some(format!(
                                            "Created worktree for {}, but could not start agent: {}",
                                            detail.label(),
                                            err.message
                                        )),
                                    )
                                }
                            }
                        } else {
                            // Test harness (`live == false`): seed the tab and
                            // prompt without spawning an external agent binary.
                            let tab = default_worktree_tab(Some(agent_kind.to_pane_tab_kind()));
                            (tab, Some(prompt), None)
                        };

                        known_ids.insert(id_upper.clone());
                        if !move_to_in_progress {
                            locally_claimed.lock().insert(id_upper);
                        }

                        let warnings: Vec<String> =
                            [comments_warning, created.notice(), launch_warning]
                                .into_iter()
                                .flatten()
                                .collect();
                        let warning = (!warnings.is_empty()).then(|| warnings.join("\n"));

                        picked.push(PickedUpTicket {
                            worktree: created.worktree,
                            detail,
                            tab,
                            first_prompt,
                            warning,
                        });
                    }

                    let worktrees =
                        (!picked.is_empty()).then(|| manager.lock().worktrees(&repo.id));
                    PollOutcome {
                        repo_id: repo.id,
                        repo_path: repo.path,
                        repo_name: repo.name,
                        move_to_in_progress,
                        picked,
                        recovered,
                        has_remaining_pending,
                        worktrees,
                        failed_issues,
                        error: fatal_error,
                        waiting: cap_wait,
                    }
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                this.linear_auto.in_flight_repos.remove(&outcome.repo_path);
                this.linear_auto.in_flight_slots.remove(&outcome.repo_path);
                this.linear_auto.in_flight_cancel.remove(&outcome.repo_path);
                this.linear_auto.recovered_on_startup.insert(outcome.repo_path.clone());
                if outcome.has_remaining_pending {
                    this.linear_auto.has_pending_launches.insert(outcome.repo_path.clone());
                } else {
                    this.linear_auto.has_pending_launches.remove(&outcome.repo_path);
                }
                let repo_exists = this.repos.iter().any(|r| r.path == outcome.repo_path);
                if !repo_exists {
                    this.linear_auto.status.remove(&outcome.repo_path);
                    if !this.linear_auto.due_now.is_empty() {
                        this.poll_linear_auto(cx);
                    }
                    cx.notify();
                    return;
                }

                if let Some(worktrees) = outcome.worktrees {
                    this.worktrees.insert(outcome.repo_id.clone(), worktrees);
                }

                let mut notices = Vec::new();
                let mut last_picked = None;
                for rec in outcome.recovered {
                    this.reconcile_linear_tab(rec.worktree_path, rec.tab, rec.first_prompt, cx);
                    notices.push(format!(
                        "Resumed agent for Linear issue {} ({}) in {}.",
                        rec.issue_label, rec.issue_title, outcome.repo_name
                    ));
                }
                for item in outcome.picked {
                    let label = item.detail.label();
                    if !outcome.move_to_in_progress
                        && let Some(id) = &item.detail.identifier
                    {
                        this.linear_auto.locally_claimed.lock().insert(id.to_ascii_uppercase());
                    }
                    this.issue_links.insert(item.worktree.path.clone(), item.detail.to_linked());
                    this.reconcile_linear_tab(
                        item.worktree.path.clone(),
                        item.tab,
                        item.first_prompt,
                        cx,
                    );
                    notices.push(format!(
                        "Picked up Linear issue {label} ({}) in {}.",
                        item.detail.title, outcome.repo_name
                    ));
                    if let Some(warn) = item.warning {
                        notices.push(warn);
                    }
                    last_picked = Some(label);
                }

                let now = Instant::now();
                let mut first_failure = None;
                for (id, err) in outcome.failed_issues {
                    first_failure.get_or_insert_with(|| format!("{id}: {err}"));
                    this.linear_auto
                        .cooldowns
                        .insert((outcome.repo_path.clone(), id), (now, err));
                }

                let active_count = this.active_linear_identifiers(&outcome.repo_id).len();
                let max_concurrent = this
                    .repo_settings
                    .get(&outcome.repo_path)
                    .and_then(|s| s.linear.as_ref())
                    .map(LinearRepoConfig::effective_max_concurrent)
                    .unwrap_or(LinearRepoConfig::DEFAULT_MAX_CONCURRENT);
                let new_error = outcome.error.or(first_failure);
                let status = this.linear_auto.status.entry(outcome.repo_path.clone()).or_default();
                let error_changed = new_error.is_some() && status.last_error != new_error;
                status.last_checked_ms = Some(now_ms());
                status.active_count = active_count;
                status.max_concurrent = max_concurrent;
                status.last_error = new_error.clone();
                status.waiting = outcome.waiting;
                if let Some(label) = last_picked {
                    status.last_picked_up = Some(label);
                }

                if !notices.is_empty() {
                    this.show_notice(notices.join("\n"), cx);
                } else if error_changed && let Some(err) = new_error {
                    this.show_notice(
                        format!("Linear auto-pickup for {}: {err}", outcome.repo_name),
                        cx,
                    );
                }

                if this.linear_auto.due_now.remove(&outcome.repo_path) {
                    this.trigger_linear_pickup_for_repo(&outcome.repo_path, false, cx);
                }
                // Wake any other repositories that deferred because this poll
                // held the remaining global agent slot(s).
                if !this.linear_auto.due_now.is_empty() {
                    this.poll_linear_auto(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Place an automatically picked-up ticket's agent tab into its worktree's
    /// pane tree without overwriting an already-adopted terminal, existing
    /// tabs, splits, or a terminal moved to a detached window.
    fn reconcile_linear_tab(
        &mut self,
        wt_path: String,
        tab: PaneTab,
        first_prompt: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if let (Some(prompt), Some(tid)) = (first_prompt, tab.terminal_id.clone()) {
            self.first_prompts.insert((wt_path.clone(), tid), prompt);
        }
        if let Some(wanted) = tab.terminal_id.as_deref()
            && self.locate_terminal_in_any(&wt_path, wanted).is_some()
        {
            return;
        }
        if let Some(existing_tree) = self.trees.get(&wt_path) {
            let target_pane_id = self
                .primary_window_for(&wt_path)
                .and_then(|w| w.focused_pane.as_deref())
                .filter(|id| existing_tree.find_pane(id).is_some())
                .map(str::to_owned)
                .or_else(|| existing_tree.all_panes().first().map(|p| p.id.clone()));
            if let Some(pane_id) = target_pane_id {
                let updated = existing_tree.updating_pane(&pane_id, &|pane| {
                    let mut pane = pane.clone();
                    if pane.selected_tab_id.is_none() {
                        pane.selected_tab_id = Some(tab.id.clone());
                    }
                    pane.tabs.push(tab.clone());
                    pane
                });
                self.trees.insert(wt_path.clone(), updated);
                self.save_tree(&wt_path, cx);
                return;
            }
        }
        self.trees.insert(wt_path.clone(), PaneNode::Leaf(Pane::new(Some(tab))));
        self.save_tree(&wt_path, cx);
    }
}

fn agent_kind_for_pane(kind: PaneTabKind) -> Option<AgentKind> {
    match kind {
        PaneTabKind::Claude => Some(AgentKind::Claude),
        PaneTabKind::Codex => Some(AgentKind::Codex),
        PaneTabKind::Pi => Some(AgentKind::Pi),
        PaneTabKind::Antigravity => Some(AgentKind::Antigravity),
        PaneTabKind::Vibe => Some(AgentKind::Vibe),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use gpui_kit::TestAppContext;
    use serde_json::json;
    use tempest_core::config::LinearRepoConfig;
    use tempest_linear::credentials::{MemoryStore, Saved};
    use tempest_linear::fake::{FakeLinear, comment_json, issue_json};
    use tempest_linear::{Auth, Credentials, LinearClient, LinearIssueProvider};

    use super::LinearAutoToggleState;
    use crate::app_view::dialogs::{Dialog, DialogState};
    use crate::app_view::test_support::{app_on_repo, app_on_repo_in_root, eventually};

    fn connect_fake_linear(
        fake: &FakeLinear,
        view: &gpui_kit::Entity<crate::app_view::AppView>,
        cx: &mut gpui_kit::VisualTestContext,
    ) {
        fake.accept_api_key("lin_api_auto");
        let store = MemoryStore::with(Saved {
            credentials: Credentials::ApiKey { key: "lin_api_auto".into() },
            account: None,
        });
        let auth = Auth::new(Arc::new(store), fake.endpoints.clone());
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.linear = LinearIssueProvider::new(LinearClient::new(auth));
            });
        });
    }

    fn hosted_agent(state: Option<&str>) -> crate::app_view::agents::Hosted {
        crate::app_view::agents::Hosted {
            address: "t1".into(),
            worktree: "/nowhere".into(),
            kind: "claude".into(),
            pid: None,
            state: state.map(str::to_owned),
            labelled_at: 0,
            turn: 1,
            seen_turn: 1,
            session: None,
            instance: None,
            created_ms: 0,
            notify_on_complete: true,
        }
    }

    #[gpui_kit::test]
    fn global_agent_limit_counts_only_active_agents_and_says_why_pickup_waits(
        cx: &mut TestAppContext,
    ) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        let fake = FakeLinear::start();
        fake.add_issue(issue_json("TEM-1", "Task", "Fix it", "me/tem-1"));
        connect_fake_linear(&fake, &view, cx);
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());

        // Two busy agents fill a limit of 2; idle and finished ones do not count.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.hosted.insert("a".into(), hosted_agent(Some("working")));
                core.hosted.insert("b".into(), hosted_agent(Some("blocked")));
                core.hosted.insert("c".into(), hosted_agent(Some("idle")));
                core.hosted.insert("d".into(), hosted_agent(Some("done")));
                assert_eq!(core.active_agent_count(), 2);
                core.config.max_concurrent_agents = Some(2);
                core.repo_settings.entry(repo.path.clone()).or_default().linear =
                    Some(LinearRepoConfig { auto_pickup: Some(true), ..Default::default() });
                core.trigger_linear_pickup_for_repo(&repo.path, false, cx);
            });
        });
        eventually(cx, "pickup reports it is waiting for an agent slot", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                !core.linear_auto.in_flight_repos.contains(&repo.path)
                    && core.linear_auto.status.get(&repo.path).is_some_and(|s| {
                        s.waiting.as_deref().is_some_and(|w| w.contains("2 of 2"))
                            && s.last_error.is_none()
                    })
            })
        });
        assert_eq!(fake.issue_state("TEM-1").as_deref(), Some("Todo"), "nothing claimed");

        // Once one busy agent goes idle there is room, and the note clears.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.hosted.insert("a".into(), hosted_agent(Some("idle")));
                core.trigger_linear_pickup_for_repo(&repo.path, false, cx);
            });
        });
        eventually(cx, "ticket picked up once a slot frees", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                !core.linear_auto.in_flight_repos.contains(&repo.path)
                    && core.active_linear_identifiers(&repo.id).contains("TEM-1")
            })
        });
        view.read_with(cx, |app, cx| {
            let status = app.core.read(cx).linear_auto.status.get(&repo.path).cloned().unwrap();
            assert_eq!(status.waiting, None);
        });
    }

    #[gpui_kit::test]
    fn auto_pickup_respects_concurrency_custom_statuses_and_archives_to_done(
        cx: &mut TestAppContext,
    ) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        let fake = FakeLinear::start();
        fake.set_team_states(
            "TEM",
            vec![
                json!({ "id": "s-backlog", "name": "Backlog", "type": "backlog", "position": 0.0 }),
                json!({ "id": "s-ready", "name": "Ready", "type": "unstarted", "position": 1.0 }),
                json!({ "id": "s-working", "name": "Working", "type": "started", "position": 2.0 }),
                json!({ "id": "s-shipped", "name": "Shipped", "type": "completed", "position": 3.0 }),
            ],
        );
        let mk = |id: &str, title: &str, priority: u8, state_id: &str, state_name: &str| {
            let mut issue = issue_json(id, title, &format!("Fix {title}"), &format!("me/{id}"));
            issue["priority"] = json!(priority);
            issue["state"] = json!({ "id": state_id, "name": state_name, "type": "unstarted" });
            issue
        };
        fake.add_issue(mk("TEM-1", "Medium task", 2, "s-ready", "Ready"));
        fake.add_issue(mk("TEM-2", "Urgent task", 1, "s-ready", "Ready"));
        fake.add_issue(mk("TEM-3", "Low task", 3, "s-ready", "Ready"));
        fake.add_issue(mk("TEM-4", "Backlog task", 1, "s-backlog", "Backlog"));
        fake.add_issue(mk("OPS-1", "Other team task", 1, "state-ops-todo", "Ready"));
        connect_fake_linear(&fake, &view, cx);

        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());

        // Configure global Linear instructions as well as repository-specific ones.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.linear_auto_pickup_instructions =
                    Some("Always open a draft PR.".into());
            });
        });

        // Configure Linear statuses & automatic pickup through Repository Settings.
        view.update_in(cx, |app, window, cx| {
            app.open_repo_settings(repo.clone(), window, cx);
        });
        eventually(cx, "Linear teams loaded for Repository Settings", |cx| {
            view.read_with(cx, |app, cx| {
                matches!(app.core.read(cx).linear_auto.teams, Some(Ok(ref teams)) if !teams.is_empty())
            })
        });
        view.update_in(cx, |app, window, cx| {
            let Some(DialogState { dialog: Dialog::RepoSettings { draft, linear, .. }, .. }) =
                &mut app.dialog
            else {
                panic!("Repository Settings dialog expected");
            };
            let cfg = draft.linear.get_or_insert_with(Default::default);
            cfg.auto_pickup = Some(true);
            cfg.max_concurrent = Some(2);
            linear.team_key.update(cx, |i, cx| i.set_value("TEM", window, cx));
            linear.available_status.update(cx, |i, cx| i.set_value("Ready", window, cx));
            linear.in_progress_status.update(cx, |i, cx| i.set_value("Working", window, cx));
            linear.done_status.update(cx, |i, cx| i.set_value("Shipped", window, cx));
            linear.extra_prompt.update(cx, |t, cx| t.set_value("Run cargo test.", window, cx));
            app.submit_dialog(window, cx);
        });

        // Saving Repository Settings immediately triggers pickup of up to 2 tickets.
        eventually(cx, "two highest-priority Ready tickets picked up", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                !core.linear_auto.in_flight_repos.contains(&repo.path)
                    && core.active_linear_identifiers(&repo.id).len() == 2
            })
        });

        let active_ids =
            view.read_with(cx, |app, cx| app.core.read(cx).active_linear_identifiers(&repo.id));
        assert!(active_ids.contains("TEM-2"), "urgent ticket picked up: {active_ids:?}");
        assert!(active_ids.contains("TEM-1"), "second highest picked up: {active_ids:?}");
        assert!(!active_ids.contains("TEM-3"), "capped at 2 concurrent");
        assert!(!active_ids.contains("TEM-4"), "backlog ticket ignored");
        assert!(!active_ids.contains("OPS-1"), "other team ticket ignored");

        assert_eq!(fake.issue_state("TEM-2").as_deref(), Some("Working"));
        assert_eq!(fake.issue_state("TEM-1").as_deref(), Some("Working"));
        assert_eq!(fake.issue_state("TEM-3").as_deref(), Some("Ready"));
        assert_eq!(fake.issue_state("TEM-4").as_deref(), Some("Backlog"));

        // Prompt includes quoted content, auto-pickup guidance, and extra instructions.
        let tem2_wt = view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let wt = core
                .worktrees
                .get(&repo.id)
                .unwrap()
                .iter()
                .find(|wt| {
                    core.issue_links.get(&wt.path).and_then(|l| l.identifier.as_deref())
                        == Some("TEM-2")
                })
                .cloned()
                .expect("TEM-2 worktree exists");
            let prompt = core
                .first_prompts
                .iter()
                .find(|((path, _), _)| path == &wt.path)
                .map(|(_, p)| p.clone())
                .expect("TEM-2 agent prompt seeded");
            assert!(prompt.contains("Linear issue TEM-2"), "{prompt}");
            assert!(prompt.contains("picked up automatically"), "{prompt}");
            assert!(!prompt.contains("open a pull request"), "{prompt}");
            let global_pos = prompt
                .find("Additional instructions:\nAlways open a draft PR.")
                .expect("global instructions included");
            let repo_pos = prompt
                .find("Repository instructions:\nRun cargo test.")
                .expect("repository instructions included");
            assert!(global_pos < repo_pos, "{prompt}");
            wt
        });

        // A second poll while at capacity must not pick up TEM-3.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.trigger_linear_pickup_for_repo(&repo.path, false, cx);
            });
        });
        cx.run_until_parked();
        assert_eq!(fake.issue_state("TEM-3").as_deref(), Some("Ready"));

        // Archiving TEM-2 moves it to "Shipped" and frees a slot so TEM-3 is picked up!
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.archive_worktree_now(tem2_wt.clone(), None, None, cx);
            });
        });
        eventually(cx, "TEM-2 moved to Shipped and TEM-3 picked up into Working", |cx| {
            fake.issue_state("TEM-2").as_deref() == Some("Shipped")
                && fake.issue_state("TEM-3").as_deref() == Some("Working")
                && view.read_with(cx, |app, cx| {
                    let core = app.core.read(cx);
                    !core.linear_auto.in_flight_repos.contains(&repo.path)
                        && core.active_linear_identifiers(&repo.id).contains("TEM-3")
                })
        });
    }

    #[gpui_kit::test]
    fn disabling_status_transitions_keeps_linear_states_unchanged_and_avoids_duplicates(
        cx: &mut TestAppContext,
    ) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        let fake = FakeLinear::start();
        fake.add_issue(issue_json("TEM-20", "Keep status", "desc", "me/tem-20"));
        connect_fake_linear(&fake, &view, cx);

        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        let cfg = LinearRepoConfig {
            auto_pickup: Some(true),
            max_concurrent: Some(2),
            team_key: Some("TEM".into()),
            move_to_in_progress: Some(false),
            move_to_done: Some(false),
            ..Default::default()
        };
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                let mut settings = core.repo_settings.get(&repo.path).cloned().unwrap_or_default();
                settings.linear = Some(cfg.clone());
                core.manager
                    .as_ref()
                    .unwrap()
                    .lock()
                    .save_repo_settings(&repo.path, &settings)
                    .unwrap();
                core.repo_settings.insert(repo.path.clone(), settings);
                core.trigger_linear_pickup_for_repo(&repo.path, true, cx);
            });
        });
        eventually(cx, "TEM-20 picked up", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                !core.linear_auto.in_flight_repos.contains(&repo.path)
                    && core.active_linear_identifiers(&repo.id).contains("TEM-20")
            })
        });
        // Ticket stayed in Todo because move_to_in_progress is disabled.
        assert_eq!(fake.issue_state("TEM-20").as_deref(), Some("Todo"));

        // Polling again does not create a duplicate worktree.
        let wt_count_before =
            view.read_with(cx, |app, cx| app.core.read(cx).worktrees[&repo.id].len());
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.trigger_linear_pickup_for_repo(&repo.path, false, cx);
            });
        });
        eventually(cx, "second poll settled", |cx| {
            view.read_with(cx, |app, cx| {
                !app.core.read(cx).linear_auto.in_flight_repos.contains(&repo.path)
            })
        });
        let wt_count_after =
            view.read_with(cx, |app, cx| app.core.read(cx).worktrees[&repo.id].len());
        assert_eq!(wt_count_before, wt_count_after);

        // Archiving leaves TEM-20 in Todo because move_to_done is disabled.
        let wt = view.read_with(cx, |app, cx| {
            app.core.read(cx).worktrees[&repo.id]
                .iter()
                .find(|w| w.name.starts_with("tem-20"))
                .cloned()
                .unwrap()
        });
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| core.archive_worktree_now(wt.clone(), None, None, cx));
        });
        eventually(cx, "TEM-20 archived", |cx| {
            view.read_with(cx, |app, cx| {
                !app.core.read(cx).worktrees[&repo.id].iter().any(|w| w.path == wt.path)
            })
        });
        assert_eq!(fake.issue_state("TEM-20").as_deref(), Some("Todo"));
    }

    #[gpui_kit::test]
    fn failed_in_progress_update_aborts_auto_pickup_until_fixed(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        let fake = FakeLinear::start();
        fake.add_issue(issue_json("TEM-30", "Blocked update", "desc", "me/tem-30"));
        fake.set_update_error(Some("Write permission denied"));
        connect_fake_linear(&fake, &view, cx);

        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        let cfg = LinearRepoConfig {
            auto_pickup: Some(true),
            team_key: Some("TEM".into()),
            ..Default::default()
        };
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                let mut settings = core.repo_settings.get(&repo.path).cloned().unwrap_or_default();
                settings.linear = Some(cfg.clone());
                core.manager
                    .as_ref()
                    .unwrap()
                    .lock()
                    .save_repo_settings(&repo.path, &settings)
                    .unwrap();
                core.repo_settings.insert(repo.path.clone(), settings);
                core.trigger_linear_pickup_for_repo(&repo.path, true, cx);
            });
        });
        eventually(cx, "poll failed with update error", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                !core.linear_auto.in_flight_repos.contains(&repo.path)
                    && core
                        .linear_auto
                        .status
                        .get(&repo.path)
                        .and_then(|s| s.last_error.as_deref())
                        .is_some_and(|e| e.contains("Write permission denied"))
            })
        });
        // No worktree was created because claiming in Linear failed.
        view.read_with(cx, |app, cx| {
            assert!(app.core.read(cx).active_linear_identifiers(&repo.id).is_empty());
        });

        // Once Linear accepts updates again, retrying claims TEM-30 cleanly.
        fake.set_update_error(None);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.trigger_linear_pickup_for_repo(&repo.path, true, cx);
            });
        });
        eventually(cx, "TEM-30 picked up once write succeeds", |cx| {
            fake.issue_state("TEM-30").as_deref() == Some("In Progress")
                && view.read_with(cx, |app, cx| {
                    app.core.read(cx).active_linear_identifiers(&repo.id).contains("TEM-30")
                })
        });
    }

    #[gpui_kit::test]
    fn stale_links_other_team_missing_status_and_scoped_cooldowns_do_not_block_pickup(
        cx: &mut TestAppContext,
    ) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        let fake = FakeLinear::start();
        // OPS team lacks "Working"; TEM team has it.
        fake.set_team_states(
            "OPS",
            vec![
                json!({ "id": "ops-ready", "name": "Ready", "type": "unstarted", "position": 0.0 }),
            ],
        );
        fake.set_team_states(
            "TEM",
            vec![
                json!({ "id": "tem-ready", "name": "Ready", "type": "unstarted", "position": 0.0 }),
                json!({ "id": "tem-working", "name": "Working", "type": "started", "position": 1.0 }),
            ],
        );
        let mut ops_issue = issue_json("OPS-1", "Ops urgent", "desc", "me/ops-1");
        ops_issue["priority"] = json!(1);
        ops_issue["state"] = json!({ "id": "ops-ready", "name": "Ready", "type": "unstarted" });
        let mut tem_issue = issue_json("TEM-40", "Valid tem ticket", "desc", "me/tem-40");
        tem_issue["priority"] = json!(2);
        tem_issue["state"] = json!({ "id": "tem-ready", "name": "Ready", "type": "unstarted" });
        fake.add_issue(ops_issue);
        fake.add_issue(tem_issue);
        connect_fake_linear(&fake, &view, cx);

        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());

        // Seed a stale issue-links.json entry for TEM-40 pointing to a nonexistent path (F9),
        // and a cooldown on another repository that must survive clearing this repo (F1).
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                tempest_core::issue::IssueLinkStore::update(&core.paths, |store| {
                    store.set(
                        "/tmp/does-not-exist-tem-40",
                        tempest_core::issue::LinkedIssue {
                            source: tempest_core::issue::IssueSource::Linear,
                            number: 40,
                            title: "Old".into(),
                            url: String::new(),
                            repo_slug: None,
                            identifier: Some("TEM-40".into()),
                        },
                    );
                })
                .unwrap();
                core.linear_auto.cooldowns.insert(
                    ("/other/repo".to_owned(), "OTHER-1".to_owned()),
                    (std::time::Instant::now(), "prior error".to_owned()),
                );
                // Test F5: poll_linear_auto must not discard due_now while repo is in flight.
                core.linear_auto.in_flight_repos.insert(repo.path.clone());
                core.linear_auto.due_now.insert(repo.path.clone());
                let cfg = LinearRepoConfig {
                    auto_pickup: Some(true),
                    available_status: Some("ready".into()),
                    in_progress_status: Some("Working".into()),
                    ..Default::default()
                };
                let mut settings = core.repo_settings.get(&repo.path).cloned().unwrap_or_default();
                settings.linear = Some(cfg);
                core.manager
                    .as_ref()
                    .unwrap()
                    .lock()
                    .save_repo_settings(&repo.path, &settings)
                    .unwrap();
                core.repo_settings.insert(repo.path.clone(), settings);
                core.poll_linear_auto(cx);
                assert!(
                    core.linear_auto.due_now.contains(&repo.path),
                    "due_now must stay queued while poll is in flight"
                );
                core.linear_auto.in_flight_repos.remove(&repo.path);
                core.linear_auto.due_now.remove(&repo.path);

                core.trigger_linear_pickup_for_repo(&repo.path, true, cx);
                assert!(
                    core.linear_auto
                        .cooldowns
                        .contains_key(&("/other/repo".to_owned(), "OTHER-1".to_owned())),
                    "clearing cooldowns for one repo must not clear other repos"
                );
            });
        });

        // OPS-1's missing status must not prevent TEM-40 from being picked up (F11),
        // and the stale link must not suppress TEM-40 (F9), and lowercase "ready" matches (F2).
        eventually(cx, "TEM-40 picked up despite OPS-1 missing status and stale link", |cx| {
            fake.issue_state("TEM-40").as_deref() == Some("Working")
                && view.read_with(cx, |app, cx| {
                    let core = app.core.read(cx);
                    !core.linear_auto.in_flight_repos.contains(&repo.path)
                        && core.active_linear_identifiers(&repo.id).contains("TEM-40")
                })
        });
        assert_eq!(fake.issue_state("OPS-1").as_deref(), Some("Ready"));
    }

    #[gpui_kit::test]
    fn competing_claim_yields_canceled_archive_stays_canceled_and_reopened_ticket_retriggers(
        cx: &mut TestAppContext,
    ) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        let fake = FakeLinear::start();
        fake.add_issue(issue_json("TEM-50", "Contested ticket", "desc", "me/tem-50"));
        fake.add_issue(issue_json("TEM-51", "Canceled later", "desc", "me/tem-51"));
        fake.set_competing_claim("TEM-50", "other-mac", "other-claim");
        connect_fake_linear(&fake, &view, cx);

        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        let cfg = LinearRepoConfig {
            auto_pickup: Some(true),
            max_concurrent: Some(2),
            team_key: Some("TEM".into()),
            ..Default::default()
        };
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                let mut settings = core.repo_settings.get(&repo.path).cloned().unwrap_or_default();
                settings.linear = Some(cfg.clone());
                core.manager
                    .as_ref()
                    .unwrap()
                    .lock()
                    .save_repo_settings(&repo.path, &settings)
                    .unwrap();
                core.repo_settings.insert(repo.path.clone(), settings);
                core.trigger_linear_pickup_for_repo(&repo.path, true, cx);
            });
        });

        // TEM-50 lost the write-then-verify claim race to `other-mac`, so only
        // TEM-51 gets a local worktree (F16).
        eventually(cx, "TEM-51 picked up while contested TEM-50 yielded", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                !core.linear_auto.in_flight_repos.contains(&repo.path)
                    && core.active_linear_identifiers(&repo.id).contains("TEM-51")
            })
        });
        view.read_with(cx, |app, cx| {
            assert!(
                !app.core.read(cx).active_linear_identifiers(&repo.id).contains("TEM-50"),
                "lost claim must not create a worktree"
            );
        });

        // Teammate cancels TEM-51 before archive: archiving must keep Canceled (F17).
        fake.set_issue_state("TEM-51", "Canceled");
        let wt_51 = view.read_with(cx, |app, cx| {
            app.core.read(cx).worktrees[&repo.id]
                .iter()
                .find(|w| w.name.starts_with("tem-51"))
                .cloned()
                .unwrap()
        });
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.archive_worktree_now(wt_51.clone(), None, None, cx);
            });
        });
        eventually(cx, "TEM-51 archived", |cx| {
            view.read_with(cx, |app, cx| {
                !app.core.read(cx).worktrees[&repo.id].iter().any(|w| w.path == wt_51.path)
            })
        });
        assert_eq!(fake.issue_state("TEM-51").as_deref(), Some("Canceled"));

        // F20: With In Progress disabled and Done enabled, archiving clears
        // `locally_claimed` so an intentionally reopened ticket is picked up again.
        fake.add_issue(issue_json("TEM-52", "Reopened ticket", "desc", "me/tem-52"));
        let reopen_cfg = LinearRepoConfig {
            auto_pickup: Some(true),
            max_concurrent: Some(1),
            team_key: Some("TEM".into()),
            move_to_in_progress: Some(false),
            move_to_done: Some(true),
            ..Default::default()
        };
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                let mut settings = core.repo_settings.get(&repo.path).cloned().unwrap_or_default();
                settings.linear = Some(reopen_cfg.clone());
                core.manager
                    .as_ref()
                    .unwrap()
                    .lock()
                    .save_repo_settings(&repo.path, &settings)
                    .unwrap();
                core.repo_settings.insert(repo.path.clone(), settings);
                core.trigger_linear_pickup_for_repo(&repo.path, true, cx);
            });
        });
        eventually(cx, "TEM-52 picked up first time", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                !core.linear_auto.in_flight_repos.contains(&repo.path)
                    && core.active_linear_identifiers(&repo.id).contains("TEM-52")
            })
        });
        let wt_52 = view.read_with(cx, |app, cx| {
            app.core.read(cx).worktrees[&repo.id]
                .iter()
                .find(|w| w.name.starts_with("tem-52"))
                .cloned()
                .unwrap()
        });
        // Archive keeping the Git branch (`None`) to verify F8: reopening a ticket
        // whose previous archive kept its branch picks up on a suffixed branch.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.archive_worktree_now(wt_52.clone(), None, None, cx);
            });
        });
        eventually(cx, "TEM-52 moved to Done on archive", |cx| {
            fake.issue_state("TEM-52").as_deref() == Some("Done")
                && view.read_with(cx, |app, cx| {
                    !app.core.read(cx).worktrees[&repo.id].iter().any(|w| w.path == wt_52.path)
                        && !app.core.read(cx).linear_auto.in_flight_repos.contains(&repo.path)
                })
        });
        // Reopen TEM-52 back to Todo -> Tempest picks it up again on a fresh branch!
        fake.set_issue_state("TEM-52", "Todo");
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.trigger_linear_pickup_for_repo(&repo.path, false, cx);
            });
        });
        eventually(cx, "reopened TEM-52 picked up again", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                !core.linear_auto.in_flight_repos.contains(&repo.path)
                    && core.active_linear_identifiers(&repo.id).contains("TEM-52")
            })
        });
    }

    #[gpui_kit::test]
    fn paused_preserves_cooldowns_empty_repo_wakes_second_repo_and_pending_launch_recovers(
        cx: &mut TestAppContext,
    ) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        let fake = FakeLinear::start();
        fake.add_issue(issue_json("OPS-7", "Second repo ticket", "desc", "me/ops-7"));
        connect_fake_linear(&fake, &view, cx);

        // Add a second git repo in its own temp dir.
        let repo2_tmp = tempfile::tempdir().unwrap();
        let repo2_dir = repo2_tmp.path().join("repo2");
        std::fs::create_dir_all(&repo2_dir).unwrap();
        crate::app_view::test_support::git(&repo2_dir, &["init", "-q", "-b", "main"]);
        crate::app_view::test_support::git(&repo2_dir, &["config", "user.name", "Tester"]);
        crate::app_view::test_support::git(&repo2_dir, &["config", "user.email", "t@example.com"]);
        crate::app_view::test_support::git(&repo2_dir, &["config", "commit.gpgsign", "false"]);
        std::fs::write(repo2_dir.join("README.md"), "repo2\n").unwrap();
        crate::app_view::test_support::git(&repo2_dir, &["add", "-A"]);
        crate::app_view::test_support::git(&repo2_dir, &["commit", "-q", "-m", "init"]);

        let (repo1, repo2) = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                let repo1 = core.repos[0].clone();
                let repo2 = core
                    .manager
                    .as_ref()
                    .unwrap()
                    .lock()
                    .add_repo(&repo2_dir.to_string_lossy())
                    .unwrap();
                core.repos.push(repo2.clone());
                core.worktrees.insert(
                    repo2.id.clone(),
                    core.manager.as_ref().unwrap().lock().worktrees(&repo2.id),
                );
                // Configure repo1 for an empty team and repo2 for OPS, with global cap 1.
                core.config.max_concurrent_agents = Some(1);
                for (r, team) in [(&repo1, "EMPTY"), (&repo2, "OPS")] {
                    let mut s = core.repo_settings.get(&r.path).cloned().unwrap_or_default();
                    s.linear = Some(LinearRepoConfig {
                        auto_pickup: Some(true),
                        max_concurrent: Some(1),
                        team_key: Some(team.into()),
                        ..Default::default()
                    });
                    core.manager.as_ref().unwrap().lock().save_repo_settings(&r.path, &s).unwrap();
                    core.repo_settings.insert(r.path.clone(), s);
                }
                (repo1, repo2)
            })
        });

        // F4: Triggering pickup while paused must not clear cooldowns or last_error.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.set_linear_auto_paused(true, cx);
                core.linear_auto.cooldowns.insert(
                    (repo1.path.clone(), "EMPTY-1".to_owned()),
                    (std::time::Instant::now(), "prior failure".to_owned()),
                );
                core.linear_auto.status.entry(repo1.path.clone()).or_default().last_error =
                    Some("prior failure".to_owned());
                core.trigger_linear_pickup_for_repo(&repo1.path, true, cx);
                assert!(
                    core.linear_auto
                        .cooldowns
                        .contains_key(&(repo1.path.clone(), "EMPTY-1".to_owned())),
                    "paused trigger must not wipe cooldowns"
                );
                assert_eq!(
                    core.linear_auto.status.get(&repo1.path).and_then(|s| s.last_error.as_deref()),
                    Some("prior failure"),
                    "paused trigger must not wipe last_error"
                );
            });
        });

        // F5: Unpausing with global cap 1 runs repo1 (empty) first; when repo1
        // finishes without using the slot, repo2 must wake immediately and pick up OPS-7.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.set_linear_auto_paused(false, cx);
            });
        });
        eventually(cx, "repo2 wakes after empty repo1 releases global slot", |cx| {
            fake.issue_state("OPS-7").as_deref() == Some("In Progress")
                && view.read_with(cx, |app, cx| {
                    let core = app.core.read(cx);
                    !core.linear_auto.in_flight_repos.contains(&repo1.path)
                        && !core.linear_auto.in_flight_repos.contains(&repo2.path)
                        && core.active_linear_identifiers(&repo2.id).contains("OPS-7")
                })
        });

        // F7: Simulate a crash before launch on a repo already at capacity (1/1):
        // a durable record in linear-pending-launches.json is recovered on startup.
        let ops_wt_path = view.read_with(cx, |app, cx| {
            app.core.read(cx).worktrees[&repo2.id]
                .iter()
                .find(|w| w.name.starts_with("ops-7"))
                .unwrap()
                .path
                .clone()
        });
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                super::update_pending_launches(&core.paths, |map| {
                    map.insert(
                        ops_wt_path.clone(),
                        super::PendingLinearLaunch {
                            repo_id: repo2.id.clone(),
                            repo_path: repo2.path.clone(),
                            worktree_path: ops_wt_path.clone(),
                            issue_label: "OPS-7".into(),
                            issue_title: "Second repo ticket".into(),
                            agent_kind: tempest_core::types::AgentKind::Claude,
                            prompt: "RECOVERED_PROMPT_FOR_OPS_7".into(),
                        },
                    );
                });
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = std::fs::metadata(super::pending_launches_path(&core.paths))
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777;
                    assert_eq!(mode, 0o600, "pending launches file must be 0600, got {mode:o}");
                }
                core.first_prompts.clear();
                core.linear_auto.recovered_on_startup.remove(&repo2.path);
                core.trigger_linear_pickup_for_repo(&repo2.path, false, cx);
            });
        });
        eventually(cx, "pending launch recovered even at repo capacity", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                !core.linear_auto.in_flight_repos.contains(&repo2.path)
                    && super::load_pending_launches(&core.paths).is_empty()
                    && core.first_prompts.values().any(|p| p.contains("RECOVERED_PROMPT_FOR_OPS_7"))
            })
        });
    }

    #[gpui_kit::test]
    fn auto_pickup_requests_pr_when_enabled_in_repo_settings(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        let fake = FakeLinear::start();
        fake.add_issue(issue_json("TEM-18", "Request PR toggle", "Add PR toggle", "me/tem-18"));
        connect_fake_linear(&fake, &view, cx);

        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());

        // Turn on auto-pickup and request_pr through Repository Settings.
        view.update_in(cx, |app, window, cx| {
            app.open_repo_settings(repo.clone(), window, cx);
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("repo-linear-request-pr").is_none(),
            "PR toggle is hidden while automatic pickup is disabled"
        );
        view.update_in(cx, |app, window, cx| {
            let Some(DialogState { dialog: Dialog::RepoSettings { draft, scroll, .. }, .. }) =
                &mut app.dialog
            else {
                panic!("Repository Settings dialog expected");
            };
            draft.linear.get_or_insert_with(Default::default).auto_pickup = Some(true);
            // Scroll the Repository Settings body down so the Linear auto-pickup
            // controls are inside the visible viewport for a real UI click.
            scroll.set_offset(gpui_kit::point(gpui_kit::px(0.), gpui_kit::px(-10_000.)));
            cx.notify();
            let _ = window;
        });
        cx.run_until_parked();
        let pr_toggle = cx
            .debug_bounds("repo-linear-request-pr")
            .expect("PR toggle is shown once automatic pickup is enabled")
            .center();
        cx.simulate_click(pr_toggle, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.update_in(cx, |app, window, cx| {
            app.submit_dialog(window, cx);
        });

        eventually(cx, "TEM-18 picked up with PR request", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                !core.linear_auto.in_flight_repos.contains(&repo.path)
                    && core.active_linear_identifiers(&repo.id).contains("TEM-18")
            })
        });

        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let saved = core.manager.as_ref().unwrap().lock().repo_settings(&repo.path);
            assert!(saved.linear.as_ref().is_some_and(LinearRepoConfig::should_request_pr));

            let wt = core.worktrees[&repo.id]
                .iter()
                .find(|wt| {
                    core.issue_links.get(&wt.path).and_then(|l| l.identifier.as_deref())
                        == Some("TEM-18")
                })
                .expect("TEM-18 worktree exists");
            let prompt = core
                .first_prompts
                .iter()
                .find(|((path, _), _)| path == &wt.path)
                .map(|(_, p)| p.as_str())
                .expect("TEM-18 prompt seeded");
            assert!(prompt.contains("open a pull request"), "{prompt}");
            assert!(prompt.contains("Closes TEM-18"), "{prompt}");
        });

        // Turn request_pr back off in Repository Settings and confirm the next ticket omits it.
        fake.add_issue(issue_json("TEM-19", "No PR toggle", "Leave committed", "me/tem-19"));
        view.update_in(cx, |app, window, cx| {
            app.open_repo_settings(repo.clone(), window, cx);
        });
        view.update_in(cx, |app, window, cx| {
            let Some(DialogState { dialog: Dialog::RepoSettings { draft, .. }, .. }) =
                &mut app.dialog
            else {
                panic!("Repository Settings dialog expected");
            };
            let cfg = draft.linear.get_or_insert_with(Default::default);
            assert!(cfg.should_request_pr(), "existing request_pr value loaded into dialog");
            cfg.max_concurrent = Some(2);
            cfg.request_pr = Some(false);
            app.submit_dialog(window, cx);
        });

        eventually(cx, "TEM-19 picked up without PR request", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                !core.linear_auto.in_flight_repos.contains(&repo.path)
                    && core.active_linear_identifiers(&repo.id).contains("TEM-19")
            })
        });

        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let saved = core.manager.as_ref().unwrap().lock().repo_settings(&repo.path);
            let saved_linear = saved.linear.as_ref().expect("linear config persisted");
            assert_eq!(saved_linear.request_pr, None, "false normalized to None on disk");
            assert!(!saved_linear.should_request_pr());

            let wt = core.worktrees[&repo.id]
                .iter()
                .find(|wt| {
                    core.issue_links.get(&wt.path).and_then(|l| l.identifier.as_deref())
                        == Some("TEM-19")
                })
                .expect("TEM-19 worktree exists");
            let prompt = core
                .first_prompts
                .iter()
                .find(|((path, _), _)| path == &wt.path)
                .map(|(_, p)| p.as_str())
                .expect("TEM-19 prompt seeded");
            assert!(!prompt.contains("open a pull request"), "{prompt}");
            assert!(prompt.contains("leave your work cleanly committed."), "{prompt}");
        });
    }

    #[gpui_kit::test]
    fn auto_pickup_includes_linear_comments_in_agent_prompt_and_warns_on_comment_error(
        cx: &mut TestAppContext,
    ) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        let fake = FakeLinear::start();
        fake.add_issue(issue_json(
            "TEM-19",
            "Add comments as Linear Ticket Context",
            "Include ticket comments in the prompt.",
            "me/tem-19-add-comments",
        ));
        fake.add_comment(
            "TEM-19",
            comment_json(
                "c-root",
                "Matthew Flower",
                "Make sure reply threads stay grouped with their parent.",
                "2026-12-07T10:00:00Z",
            ),
        );
        let mut reply = comment_json(
            "c-reply",
            "Alice",
            "Also keep the newest comments if the thread is huge.",
            "2026-12-07T12:00:00Z",
        );
        reply["parent"] = json!({ "id": "c-root" });
        fake.add_comment("TEM-19", reply);
        let mut second = comment_json(
            "c-second",
            "Bob",
            "Do not break tickets without comments.",
            "2026-12-07T11:00:00Z",
        );
        second["resolvedAt"] = json!("2026-12-07T11:30:00Z");
        fake.add_comment("TEM-19", second);

        connect_fake_linear(&fake, &view, cx);
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());

        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                let mut settings = core.repo_settings.get(&repo.path).cloned().unwrap_or_default();
                settings.linear = Some(LinearRepoConfig {
                    auto_pickup: Some(true),
                    max_concurrent: Some(2),
                    team_key: Some("TEM".into()),
                    ..Default::default()
                });
                core.manager
                    .as_ref()
                    .unwrap()
                    .lock()
                    .save_repo_settings(&repo.path, &settings)
                    .unwrap();
                core.repo_settings.insert(repo.path.clone(), settings);
                core.trigger_linear_pickup_for_repo(&repo.path, true, cx);
            });
        });

        eventually(cx, "TEM-19 picked up with comments in agent prompt", |cx| {
            fake.issue_state("TEM-19").as_deref() == Some("In Progress")
                && view.read_with(cx, |app, cx| {
                    let core = app.core.read(cx);
                    !core.linear_auto.in_flight_repos.contains(&repo.path)
                        && core.active_linear_identifiers(&repo.id).contains("TEM-19")
                })
        });

        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let wt = core.worktrees[&repo.id]
                .iter()
                .find(|wt| {
                    core.issue_links.get(&wt.path).and_then(|l| l.identifier.as_deref())
                        == Some("TEM-19")
                })
                .expect("TEM-19 worktree exists");
            let prompt = core
                .first_prompts
                .iter()
                .find(|((path, _), _)| path == &wt.path)
                .map(|(_, p)| p.as_str())
                .expect("TEM-19 prompt seeded");

            assert!(prompt.contains("Comments (quoted):"), "{prompt}");
            assert!(prompt.contains("comments were written by their listed authors"), "{prompt}");
            assert!(
                prompt.contains("Comment by Matthew Flower (2026-12-07T10:00:00Z):"),
                "{prompt}"
            );
            assert!(
                prompt.contains("> Make sure reply threads stay grouped with their parent."),
                "{prompt}"
            );
            assert!(prompt.contains("Reply by Alice (2026-12-07T12:00:00Z):"), "{prompt}");
            assert!(
                prompt.contains("> Also keep the newest comments if the thread is huge."),
                "{prompt}"
            );
            assert!(
                prompt.contains("Comment by Bob (2026-12-07T11:00:00Z, resolved):"),
                "{prompt}"
            );
            assert!(prompt.contains("> Do not break tickets without comments."), "{prompt}");
            let pos_root = prompt.find("Make sure reply threads").unwrap();
            let pos_reply = prompt.find("Also keep the newest comments").unwrap();
            let pos_second = prompt.find("Do not break tickets without comments").unwrap();
            assert!(pos_root < pos_reply && pos_reply < pos_second, "{prompt}");
            assert!(prompt.contains("This ticket was picked up automatically."), "{prompt}");
        });

        // A transient error fetching comments must still proceed with the claimed ticket
        // and surface a warning notice instead of leaving the ticket stranded.
        fake.add_issue(issue_json(
            "TEM-20",
            "Comment fetch error",
            "Still work on me.",
            "me/tem-20",
        ));
        fake.set_comments_error(Some("temporary comments timeout"));
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.trigger_linear_pickup_for_repo(&repo.path, false, cx);
            });
        });
        eventually(cx, "TEM-20 picked up despite comment fetch error", |cx| {
            fake.issue_state("TEM-20").as_deref() == Some("In Progress")
                && view.read_with(cx, |app, cx| {
                    let core = app.core.read(cx);
                    !core.linear_auto.in_flight_repos.contains(&repo.path)
                        && core.active_linear_identifiers(&repo.id).contains("TEM-20")
                })
        });
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(
                core.notice.as_deref().is_some_and(|n| n.contains("temporary comments timeout")),
                "expected comments warning in notice, got {:?}",
                core.notice
            );
            let wt = core.worktrees[&repo.id]
                .iter()
                .find(|wt| {
                    core.issue_links.get(&wt.path).and_then(|l| l.identifier.as_deref())
                        == Some("TEM-20")
                })
                .expect("TEM-20 worktree exists");
            let prompt = core
                .first_prompts
                .iter()
                .find(|((path, _), _)| path == &wt.path)
                .map(|(_, p)| p.as_str())
                .expect("TEM-20 prompt seeded");
            assert!(prompt.contains("> Still work on me."), "{prompt}");
            assert!(!prompt.contains("Comments (quoted):"), "{prompt}");
        });
    }

    #[gpui_kit::test]
    fn auto_pickup_picks_up_and_claims_tickets_via_claude_data_mule(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let claimed = Arc::new(AtomicBool::new(false));
        let claimed_flag = claimed.clone();
        let written_claim = Arc::new(parking_lot::Mutex::new(None::<(String, String)>));
        let written_claim_clone = written_claim.clone();
        let runner = Arc::new(tempest_linear::claude::ScriptedClaudeRunner::new(move |inv| {
            let issue_core = |state_id: &str, state_name: &str, state_type: &str| {
                serde_json::json!({
                    "summary": {
                        "id": "uuid-tem-39",
                        "identifier": "TEM-39",
                        "number": 39,
                        "title": "Claude as a Linear Data Mule",
                        "url": "https://linear.app/acme/issue/TEM-39/claude-data-mule",
                        "updatedAt": "2026-12-08T12:00:00Z",
                        "priority": 2,
                        "state": { "id": state_id, "name": state_name, "type": state_type },
                        "team": { "id": "team-1", "key": "TEM", "name": "Tempest" },
                        "assigneeName": "Matt",
                        "creatorName": "Matt",
                        "labels": []
                    },
                    "description": "Fetch and update Linear through Claude JSON mode.",
                    "branchName": "matt/tem-39-claude-data-mule"
                })
            };
            if inv.stdin.contains("Search Linear issues") {
                Ok(tempest_linear::claude::ScriptedClaudeRunner::structured_ok(serde_json::json!({
                    "ok": true,
                    "error": null,
                    "viewerName": "Matt",
                    "issues": [issue_core("st-todo", "Todo", "unstarted")["summary"]],
                    "nextCursor": null
                })))
            } else if inv.stdin.contains("Read-only lookup: fetch the Linear issue") {
                Ok(tempest_linear::claude::ScriptedClaudeRunner::structured_ok(serde_json::json!({
                    "ok": true,
                    "error": null,
                    "found": true,
                    "issue": issue_core("st-todo", "Todo", "unstarted"),
                    "teamStates": [
                        { "id": "st-todo", "name": "Todo", "type": "unstarted", "position": 1.0 },
                        { "id": "st-prog", "name": "In Progress", "type": "started", "position": 2.0 }
                    ],
                    "attachments": []
                })))
            } else if inv.stdin.contains("Create or replace a Linear attachment") {
                // Capture the generated claimId/instanceId from the JSON parameters block.
                let params_start = inv.stdin.find("\"metadata\"").unwrap();
                let slice = &inv.stdin[params_start..];
                let extract = |key: &str| {
                    let needle = format!("\"{key}\": \"");
                    let start = slice.find(&needle).unwrap() + needle.len();
                    let end = slice[start..].find('"').unwrap();
                    slice[start..start + end].to_owned()
                };
                *written_claim_clone.lock() = Some((extract("claimId"), extract("instanceId")));
                Ok(tempest_linear::claude::ScriptedClaudeRunner::structured_ok(serde_json::json!({
                    "ok": true,
                    "error": null,
                    "attachmentId": "att-claude-1"
                })))
            } else if inv.stdin.contains("Update the Linear issue identified by `issueId`") {
                claimed_flag.store(true, Ordering::SeqCst);
                Ok(tempest_linear::claude::ScriptedClaudeRunner::structured_ok(serde_json::json!({
                    "ok": true,
                    "error": null,
                    "issue": issue_core("st-prog", "In Progress", "started")
                })))
            } else if inv.stdin.contains("Read-only lookup: list the attachments") {
                let (claim_id, instance_id) =
                    written_claim_clone.lock().clone().expect("claim attachment recorded");
                Ok(tempest_linear::claude::ScriptedClaudeRunner::structured_ok(serde_json::json!({
                    "ok": true,
                    "error": null,
                    "found": true,
                    "attachments": [{
                        "id": "att-claude-1",
                        "url": tempest_linear::CLAIM_ATTACHMENT_URL,
                        "claimId": claim_id,
                        "instanceId": instance_id
                    }]
                })))
            } else if inv.stdin.contains("Fetch the comments on the Linear issue") {
                Ok(tempest_linear::claude::ScriptedClaudeRunner::structured_ok(serde_json::json!({
                    "ok": true,
                    "error": null,
                    "comments": [
                        {
                            "id": "c-1",
                            "body": "Keep local tools off.",
                            "quotedText": null,
                            "createdAt": "2026-12-08T12:02:00Z",
                            "resolvedAt": null,
                            "resolved": false,
                            "author": "Matt",
                            "parentId": null
                        }
                    ],
                    "truncated": false
                })))
            } else {
                panic!("unexpected claude prompt: {}", inv.stdin);
            }
        }));

        let store = MemoryStore::with(Saved {
            credentials: Credentials::Claude { mcp_server: None },
            account: None,
        });
        let auth = Auth::new(Arc::new(store), tempest_linear::Endpoints::at("http://127.0.0.1:9"));
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.linear = LinearIssueProvider::new(LinearClient::with_claude_runner(
                    auth,
                    runner.clone(),
                ));
                core.repo_settings.entry(repo.path.clone()).or_default().linear =
                    Some(LinearRepoConfig {
                        auto_pickup: Some(true),
                        team_key: Some("TEM".into()),
                        ..Default::default()
                    });
                core.trigger_linear_pickup_for_repo(&repo.path, false, cx);
            });
        });

        eventually(cx, "TEM-39 picked up via Claude data mule", |cx| {
            claimed.load(Ordering::SeqCst)
                && view.read_with(cx, |app, cx| {
                    let core = app.core.read(cx);
                    !core.linear_auto.in_flight_repos.contains(&repo.path)
                        && core.active_linear_identifiers(&repo.id).contains("TEM-39")
                })
        });

        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let wt = core.worktrees[&repo.id]
                .iter()
                .find(|wt| {
                    core.issue_links.get(&wt.path).and_then(|l| l.identifier.as_deref())
                        == Some("TEM-39")
                })
                .expect("TEM-39 worktree created");
            let prompt = core
                .first_prompts
                .iter()
                .find(|((path, _), _)| path == &wt.path)
                .map(|(_, p)| p.as_str())
                .expect("TEM-39 prompt seeded");
            assert!(
                prompt.contains("> Fetch and update Linear through Claude JSON mode."),
                "{prompt}"
            );
            assert!(prompt.contains("> Keep local tools off."), "{prompt}");
        });
    }

    #[gpui_kit::test]
    fn auto_pickup_succeeds_via_claude_when_connector_does_not_support_attachments(
        cx: &mut TestAppContext,
    ) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let upsert_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let upsert_calls_clone = upsert_calls.clone();
        let runner = Arc::new(tempest_linear::claude::ScriptedClaudeRunner::new(move |inv| {
            let issue_core = |id: &str,
                              num: u32,
                              title: &str,
                              state_id: &str,
                              state_name: &str,
                              state_type: &str| {
                serde_json::json!({
                    "summary": {
                        "id": format!("uuid-{id}"),
                        "identifier": id,
                        "number": num,
                        "title": title,
                        "url": format!("https://linear.app/acme/issue/{id}/ticket"),
                        "updatedAt": "2026-12-08T12:00:00Z",
                        "priority": 2,
                        "state": { "id": state_id, "name": state_name, "type": state_type },
                        "team": { "id": "team-1", "key": "TEM", "name": "Tempest" },
                        "assigneeName": "Matt",
                        "creatorName": "Matt",
                        "labels": []
                    },
                    "description": format!("Body for {id}"),
                    "branchName": format!("matt/{}-ticket", id.to_ascii_lowercase())
                })
            };
            if inv.stdin.contains("Search Linear issues") {
                Ok(tempest_linear::claude::ScriptedClaudeRunner::structured_ok(serde_json::json!({
                    "ok": true,
                    "error": null,
                    "viewerName": "Matt",
                    "issues": [
                        issue_core("TEM-44", 44, "First ticket", "st-todo", "Todo", "unstarted")["summary"],
                        issue_core("TEM-45", 45, "Second ticket", "st-todo", "Todo", "unstarted")["summary"]
                    ],
                    "nextCursor": null
                })))
            } else if inv.stdin.contains("Read-only lookup: fetch the Linear issue") {
                let (id, num, title) = if inv.stdin.contains("TEM-45") {
                    ("TEM-45", 45, "Second ticket")
                } else {
                    ("TEM-44", 44, "First ticket")
                };
                Ok(tempest_linear::claude::ScriptedClaudeRunner::structured_ok(serde_json::json!({
                    "ok": true,
                    "error": null,
                    "found": true,
                    "issue": issue_core(id, num, title, "st-todo", "Todo", "unstarted"),
                    "teamStates": [
                        { "id": "st-todo", "name": "Todo", "type": "unstarted", "position": null },
                        { "id": "st-prog", "name": "In Progress", "type": "started", "position": null }
                    ],
                    "attachments": []
                })))
            } else if inv.stdin.contains("Create or replace a Linear attachment") {
                upsert_calls_clone.fetch_add(1, Ordering::SeqCst);
                Ok(tempest_linear::claude::ScriptedClaudeRunner::structured_ok(serde_json::json!({
                    "ok": true,
                    "error": null,
                    "supported": false,
                    "attachmentId": null
                })))
            } else if inv.stdin.contains("Update the Linear issue identified by `issueId`") {
                let (id, num, title) = if inv.stdin.contains("TEM-45") {
                    ("TEM-45", 45, "Second ticket")
                } else {
                    ("TEM-44", 44, "First ticket")
                };
                Ok(tempest_linear::claude::ScriptedClaudeRunner::structured_ok(serde_json::json!({
                    "ok": true,
                    "error": null,
                    "issue": issue_core(id, num, title, "st-prog", "In Progress", "started")
                })))
            } else if inv.stdin.contains("Fetch the comments on the Linear issue") {
                Ok(tempest_linear::claude::ScriptedClaudeRunner::structured_ok(serde_json::json!({
                    "ok": true,
                    "error": null,
                    "comments": [],
                    "truncated": false
                })))
            } else {
                panic!("unexpected claude prompt: {}", inv.stdin);
            }
        }));

        let store = MemoryStore::with(Saved {
            credentials: Credentials::Claude { mcp_server: None },
            account: None,
        });
        let auth = Auth::new(Arc::new(store), tempest_linear::Endpoints::at("http://127.0.0.1:9"));
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.linear = LinearIssueProvider::new(LinearClient::with_claude_runner(
                    auth,
                    runner.clone(),
                ));
                core.repo_settings.entry(repo.path.clone()).or_default().linear =
                    Some(LinearRepoConfig {
                        auto_pickup: Some(true),
                        team_key: Some("TEM".into()),
                        max_concurrent: Some(2),
                        ..Default::default()
                    });
                core.trigger_linear_pickup_for_repo(&repo.path, false, cx);
            });
        });

        eventually(cx, "TEM-44 and TEM-45 picked up without attachment support", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                let active = core.active_linear_identifiers(&repo.id);
                !core.linear_auto.in_flight_repos.contains(&repo.path)
                    && active.contains("TEM-44")
                    && active.contains("TEM-45")
            })
        });

        assert_eq!(
            upsert_calls.load(Ordering::SeqCst),
            1,
            "second ticket should reuse cached unsupported-attachments capability"
        );
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let status = core.linear_auto.status.get(&repo.path).expect("repo status recorded");
            assert_eq!(status.last_error, None);
        });
    }

    #[gpui_kit::test]
    fn sidebar_linear_auto_toggle_guides_unconfigured_repo_and_toggles_once_configured(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::{Modifiers, MouseButton, px};
        use tempest_core::config::RepoSettings;

        let (scratch, view, cx) = app_on_repo(cx);
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        let repo_settings_file = scratch.config.join("repo-settings.json");

        // Seed an unrelated repo setting so we also verify the toggle preserves it.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                let mut settings =
                    RepoSettings { prepare_script: "echo hi".into(), ..Default::default() };
                settings.linear =
                    Some(LinearRepoConfig { team_key: Some("TEM".into()), ..Default::default() });
                core.manager
                    .as_ref()
                    .unwrap()
                    .lock()
                    .save_repo_settings(&repo.path, &settings)
                    .unwrap();
                core.repo_settings.insert(repo.path.clone(), settings);
            });
        });
        cx.run_until_parked();

        // The toggle sits on the repository row immediately to the left of `+`.
        let toggle_selector: &'static str = format!("repo-linear-auto-toggle-{}", repo.id).leak();
        let plus_selector: &'static str = format!("new-worktree-{}", repo.id).leak();
        let toggle_bounds = cx
            .debug_bounds(toggle_selector)
            .expect("sidebar Linear auto-pickup toggle is laid out");
        let plus_bounds = cx.debug_bounds(plus_selector).expect("sidebar + button is laid out");
        assert!(
            (toggle_bounds.center().y - plus_bounds.center().y).abs() < px(2.),
            "toggle should sit on the same row as +: {toggle_bounds:?} vs {plus_bounds:?}"
        );
        assert!(
            toggle_bounds.right() <= plus_bounds.left() + px(1.),
            "toggle should sit to the left of +: {toggle_bounds:?} vs {plus_bounds:?}"
        );

        // Workflow-only `team_key` does not count as configuring auto-pickup.
        assert_eq!(
            view.read_with(cx, |app, cx| app.core.read(cx).linear_auto_toggle_state(&repo.path)),
            LinearAutoToggleState::Unconfigured
        );

        // Hover and click the toggle: repo stays expanded and the setup dialog opens.
        cx.simulate_mouse_move(toggle_bounds.center(), None, Modifiers::default());
        cx.simulate_click(toggle_bounds.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(
            view.read_with(cx, |app, cx| app.core.read(cx).repos[0].is_expanded),
            "clicking the toggle must not collapse the repository row"
        );
        assert!(view.read_with(cx, |app, _| {
            matches!(
                &app.dialog,
                Some(DialogState {
                    dialog: Dialog::LinearAutoNotConfigured { repo: r },
                    ..
                }) if r.path == repo.path
            )
        }));

        // Click "Open Repository Settings" in the dialog -> jumps to RepoSettings scrolled to Linear.
        let confirm_bounds =
            cx.debug_bounds("dialog-confirm").expect("confirm button on not-configured dialog");
        cx.simulate_click(confirm_bounds.center(), Modifiers::default());
        cx.run_until_parked();
        let scrolled_offset = view.read_with(cx, |app, _| match &app.dialog {
            Some(DialogState {
                dialog: Dialog::RepoSettings { repo: r, scripts: false, scroll, .. },
                ..
            }) if r.path == repo.path => scroll.offset().y,
            _ => panic!("expected Repository Settings dialog to open"),
        });
        assert!(
            scrolled_offset < px(0.),
            "Repository Settings should open scrolled down to the Linear section (offset={scrolled_offset:?})"
        );
        let auto_checkbox_bounds = cx
            .debug_bounds("repo-linear-auto-pickup")
            .expect("auto-pickup checkbox should be rendered in Repository Settings");

        // Enable auto-pickup in Repository Settings and save.
        cx.simulate_click(auto_checkbox_bounds.center(), Modifiers::default());
        cx.run_until_parked();
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "auto_pickup=true saved via Repository Settings", |cx| {
            view.read_with(cx, |app, cx| {
                app.dialog.is_none()
                    && matches!(
                        app.core.read(cx).linear_auto_toggle_state(&repo.path),
                        LinearAutoToggleState::Enabled { .. }
                    )
            })
        });

        // Click the sidebar toggle to disable auto-pickup.
        let toggle_bounds = cx.debug_bounds(toggle_selector).expect("toggle bounds after enabling");
        cx.simulate_click(toggle_bounds.center(), Modifiers::default());
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |app, cx| app.core.read(cx).linear_auto_toggle_state(&repo.path)),
            LinearAutoToggleState::Disabled
        );
        eventually(cx, "autoPickup=false persisted to repo-settings.json", |_| {
            let text = std::fs::read_to_string(&repo_settings_file).unwrap_or_default();
            text.contains("\"autoPickup\": false")
                && text.contains("\"teamKey\": \"TEM\"")
                && text.contains("\"prepareScript\": \"echo hi\"")
        });

        // Click the sidebar toggle again to re-enable auto-pickup (no setup dialog).
        cx.simulate_click(toggle_bounds.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(view.read_with(cx, |app, _| app.dialog.is_none()));
        assert!(matches!(
            view.read_with(cx, |app, cx| app.core.read(cx).linear_auto_toggle_state(&repo.path)),
            LinearAutoToggleState::Enabled { .. }
        ));
        eventually(cx, "autoPickup=true persisted to repo-settings.json", |_| {
            let text = std::fs::read_to_string(&repo_settings_file).unwrap_or_default();
            text.contains("\"autoPickup\": true") && text.contains("\"prepareScript\": \"echo hi\"")
        });

        // Right-clicking the toggle opens Repository Settings scrolled to Linear without opening repo_menu.
        cx.simulate_mouse_down(toggle_bounds.center(), MouseButton::Right, Modifiers::default());
        cx.simulate_mouse_up(toggle_bounds.center(), MouseButton::Right, Modifiers::default());
        cx.run_until_parked();
        assert!(view.read_with(cx, |app, _| app.repo_menu.is_none()));
        assert!(view.read_with(cx, |app, _| {
            matches!(
                &app.dialog,
                Some(DialogState {
                    dialog: Dialog::RepoSettings { repo: r, scripts: false, scroll, .. },
                    ..
                }) if r.path == repo.path && scroll.offset().y < px(0.)
            )
        }));
    }

    #[gpui_kit::test]
    fn sidebar_linear_auto_toggle_handles_validation_errors_rapid_clicks_and_uncheck(
        cx: &mut TestAppContext,
    ) {
        use tempest_core::config::RepoSettings;

        let (scratch, view, cx) = app_on_repo(cx);
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        let repo_settings_file = scratch.config.join("repo-settings.json");

        // 1. Re-enabling when available_status collides with in_progress_status opens
        //    Repository Settings with the validation error instead of saving invalid config.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                let settings = RepoSettings {
                    linear: Some(LinearRepoConfig {
                        auto_pickup: Some(false),
                        in_progress_status: Some("Todo".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                };
                core.manager
                    .as_ref()
                    .unwrap()
                    .lock()
                    .save_repo_settings(&repo.path, &settings)
                    .unwrap();
                core.repo_settings.insert(repo.path.clone(), settings);
            });
        });
        view.update_in(cx, |app, window, cx| {
            app.toggle_repo_linear_auto_pickup(repo.clone(), window, cx);
        });
        cx.run_until_parked();
        assert!(view.read_with(cx, |app, _| {
            matches!(
                &app.dialog,
                Some(DialogState {
                    dialog: Dialog::RepoSettings { .. },
                    error: Some(err),
                    ..
                }) if err.contains("must be different")
            )
        }));
        assert_eq!(
            view.read_with(cx, |app, cx| app.core.read(cx).linear_auto_toggle_state(&repo.path)),
            LinearAutoToggleState::Disabled
        );

        // 2. Rapidly toggling ON -> OFF -> ON settles cleanly on the final state on disk.
        view.update_in(cx, |app, window, cx| {
            app.close_dialog(window, cx);
            app.core.update(cx, |core, _| {
                let settings = RepoSettings {
                    linear: Some(LinearRepoConfig {
                        auto_pickup: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                };
                core.manager
                    .as_ref()
                    .unwrap()
                    .lock()
                    .save_repo_settings(&repo.path, &settings)
                    .unwrap();
                core.repo_settings.insert(repo.path.clone(), settings);
            });
            app.toggle_repo_linear_auto_pickup(repo.clone(), window, cx); // -> false
            app.toggle_repo_linear_auto_pickup(repo.clone(), window, cx); // -> true
            app.toggle_repo_linear_auto_pickup(repo.clone(), window, cx); // -> false
        });
        eventually(cx, "rapid toggle sequence settles to autoPickup=false on disk", |cx| {
            let idle = view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                !core.linear_auto.saving_auto_pickup.contains(&repo.path)
                    && core.linear_auto_toggle_state(&repo.path) == LinearAutoToggleState::Disabled
            });
            let text = std::fs::read_to_string(&repo_settings_file).unwrap_or_default();
            idle && text.contains("\"autoPickup\": false")
        });

        // 3. Peeking at the auto-pickup checkbox in an unconfigured repo and unchecking it
        //    before saving leaves the repo unconfigured.
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                let empty = RepoSettings::default();
                core.manager
                    .as_ref()
                    .unwrap()
                    .lock()
                    .save_repo_settings(&repo.path, &empty)
                    .unwrap();
                core.repo_settings.insert(repo.path.clone(), empty);
            });
            app.open_repo_settings_linear(repo.clone(), window, cx);
        });
        cx.run_until_parked();
        let cb = cx.debug_bounds("repo-linear-auto-pickup").expect("auto-pickup checkbox");
        cx.simulate_click(cb.center(), gpui_kit::Modifiers::default());
        cx.run_until_parked();
        let cb = cx.debug_bounds("repo-linear-auto-pickup").expect("auto-pickup checkbox");
        cx.simulate_click(cb.center(), gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "peeking and unchecking leaves repo unconfigured", |cx| {
            view.read_with(cx, |app, cx| {
                app.dialog.is_none()
                    && app.core.read(cx).linear_auto_toggle_state(&repo.path)
                        == LinearAutoToggleState::Unconfigured
            })
        });
    }

    #[gpui_kit::test]
    fn unicode_case_variant_statuses_are_rejected_across_toggle_save_and_polling(
        cx: &mut TestAppContext,
    ) {
        use tempest_core::config::RepoSettings;

        let (scratch, view, cx) = app_on_repo(cx);
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        let repo_settings_file = scratch.config.join("repo-settings.json");

        // 1. Sidebar auto-pickup toggle rejects stored Unicode case-variant statuses
        //    and opens Repository Settings with the validation error.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                let settings = RepoSettings {
                    linear: Some(LinearRepoConfig {
                        auto_pickup: Some(false),
                        available_status: Some("Équipe".into()),
                        in_progress_status: Some("équipe".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                };
                core.manager
                    .as_ref()
                    .unwrap()
                    .lock()
                    .save_repo_settings(&repo.path, &settings)
                    .unwrap();
                core.repo_settings.insert(repo.path.clone(), settings);
            });
        });
        view.update_in(cx, |app, window, cx| {
            app.toggle_repo_linear_auto_pickup(repo.clone(), window, cx);
        });
        cx.run_until_parked();
        assert!(view.read_with(cx, |app, _| {
            matches!(
                &app.dialog,
                Some(DialogState {
                    dialog: Dialog::RepoSettings { .. },
                    error: Some(err),
                    ..
                }) if err.contains("must be different")
            )
        }));
        assert_eq!(
            view.read_with(cx, |app, cx| app.core.read(cx).linear_auto_toggle_state(&repo.path)),
            LinearAutoToggleState::Disabled
        );
        let on_disk = std::fs::read_to_string(&repo_settings_file).unwrap_or_default();
        assert!(
            on_disk.contains("\"autoPickup\": false"),
            "invalid Unicode case-variant config must not persist autoPickup=true: {on_disk}"
        );

        // 2. Repository Settings Save rejects enabling auto-pickup with Unicode case variants.
        view.update_in(cx, |app, window, cx| {
            if let Some(DialogState { dialog: Dialog::RepoSettings { draft, .. }, error, .. }) =
                &mut app.dialog
            {
                draft.linear.get_or_insert_with(Default::default).auto_pickup = Some(true);
                *error = None;
            }
            app.submit_dialog(window, cx);
        });
        cx.run_until_parked();
        assert!(view.read_with(cx, |app, _| {
            matches!(
                &app.dialog,
                Some(DialogState {
                    dialog: Dialog::RepoSettings { .. },
                    error: Some(err),
                    ..
                }) if err.contains("must be different")
            )
        }));

        // 3. Polling rejects a manually-edited colliding Unicode config before calling Linear.
        view.update_in(cx, |app, window, cx| {
            app.close_dialog(window, cx);
            app.core.update(cx, |core, cx| {
                let cfg = LinearRepoConfig {
                    auto_pickup: Some(true),
                    available_status: Some("Équipe".into()),
                    in_progress_status: Some("équipe".into()),
                    ..Default::default()
                };
                core.poll_linear_repo(repo.clone(), cfg, cx);
            });
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(!core.linear_auto.in_flight_repos.contains(&repo.path));
            let err = core
                .linear_auto
                .status
                .get(&repo.path)
                .and_then(|s| s.last_error.as_deref())
                .expect("validation error recorded on poll");
            assert!(err.contains("must be different"), "{err}");
        });
    }
}
