//! Starting agents and making worktrees for a phone (docs/companion-api.md,
//! "Starting work"), through `tempest-control`, as the `tempest` command
//! line does.
//!
//! Everything here blocks, so the server calls it on a blocking thread.
//! What came of a request is kept with its id, so that asking again starts
//! nothing. No prompt, title or error is ever logged.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use parking_lot::Mutex;
use tempest_control::service::{Caller, Control};
use tempest_control::text::sanitize_message;
use tempest_control::types::{AgentKind, ControlError, CreateWorktreeParams, LaunchAgentParams};
use tempest_core::agents::bypass_not_ruled_out;
use tempest_core::config::{AppConfig, Paths};
use tempest_core::types::VcsType;
use tempest_hc::HcClient;
use tokio::sync::watch;

use crate::agents::{
    Agents, cut_off, delivery_unknown, failure, runs_in_a_shell, session_over, shell_input_off,
};
use crate::api::{
    self, AgentStart, ApiError, BranchChoice, CreateWorktreeRequest, LaunchOptions, LaunchRequest,
    StartMode, StartReply, StartState, Worktree,
};
use crate::checks;
use crate::hub::Hub;
use crate::once::{Once, Refusal};
use crate::options::{Options, takes_plan_mode};
use crate::server::Failure;

/// How long a request is held before it is answered `working`.
pub const WAIT: Duration = Duration::from_secs(20);
/// How long the lists have to hear of a new agent before it is answered
/// without them.
const HEARS_WITHIN: Duration = Duration::from_secs(3);
/// The most of an error or a script's output that is sent.
const MAX_MESSAGE: usize = 2000;

/// What agents started here run beside themselves: the hook helper that
/// reports their status, and `tempest`, their MCP server.
#[derive(Clone, Debug, Default)]
pub struct Programs {
    pub hook: Option<PathBuf>,
    pub tempest: Option<PathBuf>,
}

impl Programs {
    /// The ones installed with the daemon at `exe`: those of the Tempest
    /// whose bundle it is in, or the ones beside it.
    pub fn of(exe: &Path) -> Programs {
        let dir = tempest_core::companion::programs_of(exe);
        let there = |name: &str| Some(dir.as_ref()?.join(name)).filter(|path| path.is_file());
        Programs { hook: there("tempest-hook"), tempest: there("tempest") }
    }
}

/// What came of a request. Ids, not what they name: a repeat is told how
/// that is now.
#[derive(Clone, Debug, Default)]
pub struct Started {
    worktree_id: Option<String>,
    agent_id: Option<String>,
    /// The worktree was made, but not the agent.
    agent_error: Option<Failure>,
    notes: Vec<String>,
}

pub type Outcome = Result<Started, Failure>;

pub struct Starts {
    hub: Arc<Hub>,
    agents: Arc<Agents>,
    paths: Paths,
    programs: Programs,
    /// The herdr-core session agents run in.
    session: String,
    options: Options,
    asked: Once<Outcome>,
    wait: Duration,
    load: Mutex<Load>,
    /// The worktrees being made: their repository's id and name.
    making: Mutex<HashSet<(String, String)>>,
}

#[derive(Default)]
struct Load {
    under_way: usize,
    /// The daemon is stopping, and takes no more.
    stopping: bool,
}

/// An agent to start that has been checked.
struct Checked {
    kind: AgentKind,
    plan: bool,
    model: Option<String>,
    effort: Option<String>,
    prompt: Option<String>,
}

/// One start under way, until it is dropped.
struct UnderWay(Arc<Starts>);

impl Drop for UnderWay {
    fn drop(&mut self) {
        self.0.load.lock().under_way -= 1;
    }
}

/// A worktree being made, until it is dropped.
struct Making<'a>(&'a Mutex<HashSet<(String, String)>>, (String, String));

impl<'a> Making<'a> {
    fn begin(
        making: &'a Mutex<HashSet<(String, String)>>,
        which: (String, String),
    ) -> Result<Making<'a>, Failure> {
        if !making.lock().insert(which.clone()) {
            return Err(worktree_exists());
        }
        Ok(Making(making, which))
    }
}

impl Drop for Making<'_> {
    fn drop(&mut self) {
        self.0.lock().remove(&self.1);
    }
}

impl Starts {
    pub fn new(
        hub: Arc<Hub>,
        agents: Arc<Agents>,
        paths: Paths,
        programs: Programs,
        session: String,
        wait: Duration,
    ) -> Arc<Starts> {
        Arc::new(Starts {
            hub,
            agents,
            options: Options::new(paths.clone()),
            paths,
            programs,
            session,
            asked: Once::default(),
            wait,
            load: Mutex::default(),
            making: Mutex::default(),
        })
    }

    pub fn options(&self) -> LaunchOptions {
        self.options.all()
    }

    /// Take no more, and wait up to `within` for what is under way, so that
    /// stopping the daemon does not leave a worktree half made.
    pub fn finish(&self, within: Duration) {
        let until = Instant::now() + within;
        self.load.lock().stopping = true;
        while self.load.lock().under_way > 0 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn begin(self: &Arc<Self>) -> Result<UnderWay, Failure> {
        let mut load = self.load.lock();
        if load.stopping {
            return Err(failure(
                StatusCode::SERVICE_UNAVAILABLE,
                "too_busy",
                "The daemon is stopping; nothing was started",
            ));
        }
        load.under_way += 1;
        Ok(UnderWay(self.clone()))
    }

    /// Do `work` for `phone`, unless it asked for it before with this id; and
    /// say how far it has come after a while.
    pub async fn run(
        self: &Arc<Self>,
        phone: &str,
        request_id: String,
        asked: String,
        work: impl FnOnce(&Starts) -> Outcome + Send + 'static,
    ) -> Result<StartReply, Failure> {
        let starts = self.clone();
        let working = async move {
            let under_way = starts.begin()?;
            tokio::task::spawn_blocking(move || work(&under_way.0))
                .await
                .unwrap_or_else(|_| Err(unknown()))
        };
        let came = self.asked.run_within(phone, &request_id, asked, working, self.wait).await;
        match came {
            Ok((Some(outcome), repeated)) => Ok(self.reply(request_id, repeated, Some(outcome?))),
            Ok((None, repeated)) => Ok(self.reply(request_id, repeated, None)),
            Err(Refusal::Unknown) => Err(unknown()),
            Err(refusal) => Err(refusal.failure("started")),
        }
    }

    fn reply(&self, request_id: String, repeated: bool, came: Option<Started>) -> StartReply {
        let state = if came.is_some() { StartState::Done } else { StartState::Working };
        let Started { worktree_id, agent_id, agent_error, notes } = came.unwrap_or_default();
        StartReply {
            request_id,
            repeated,
            state,
            worktree: worktree_id.and_then(|id| self.listed(&id)),
            agent: agent_id.as_deref().and_then(|id| self.hub.agent(id)),
            agent_id,
            agent_error: agent_error
                .map(|Failure(_, kind, message)| ApiError { kind: kind.into(), message }),
            notes,
        }
    }

    /// The id and path the list has for a worktree just made. They are of
    /// its real path, where Tempest's folder for worktrees may be a link.
    fn as_listed(&self, id: String, path: String) -> (String, String) {
        if self.listed(&id).is_some() {
            return (id, path);
        }
        let real = std::fs::canonicalize(&path).ok();
        let same = |worktree: &Worktree| {
            worktree.host.is_none()
                && real.is_some()
                && std::fs::canonicalize(&worktree.path).ok() == real
        };
        match self.hub.worktrees().into_iter().find(same) {
            Some(worktree) => (worktree.id, worktree.path),
            None => (id, path),
        }
    }

    fn listed(&self, worktree_id: &str) -> Option<Worktree> {
        self.hub.worktrees().into_iter().find(|worktree| worktree.id == worktree_id)
    }

    // --- Launching ---

    /// Start an agent in a worktree.
    pub fn launch(&self, request: &LaunchRequest, ended: &watch::Receiver<()>) -> Outcome {
        let agent = self.check(&request.agent)?;
        let worktree = self.worktree(&request.worktree_id)?;
        let mut control = self.control(self.agents.connect()?);
        self.can_start(agent.kind, control.manager().config())?;
        let id = self.start(&mut control, &worktree.path, agent, &request.request_id, ended)?;
        Ok(Started { worktree_id: Some(worktree.id), agent_id: Some(id), ..Started::default() })
    }

    /// The worktree with this id, and only by its id.
    fn worktree(&self, id: &str) -> Result<Worktree, Failure> {
        let worktree = self.listed(id).or_else(|| {
            // Made on the Mac this moment, perhaps.
            self.hub.look_for_worktrees(&self.paths);
            self.listed(id)
        });
        match worktree {
            Some(worktree) if worktree.host.is_some() => Err(failure(
                StatusCode::CONFLICT,
                "host_not_supported",
                "Agents on an SSH host are started on the Mac, not from a phone",
            )),
            Some(worktree) => Ok(worktree),
            None => Err(no_worktree()),
        }
    }

    /// What a phone asks of an agent, once it is known to be something that
    /// may be asked.
    fn check(&self, start: &AgentStart) -> Result<Checked, Failure> {
        let kind = control_kind(start.kind);
        if let Some(model) = &start.model {
            checks::model(model)?;
        }
        if let Some(effort) = &start.effort
            && !self.options.takes_effort(kind, effort, &AppConfig::load(&self.paths))
        {
            return Err(bad("This agent does not take that effort"));
        }
        let plan = start.mode == StartMode::Plan;
        if plan && !takes_plan_mode(kind) {
            return Err(bad("This agent has no plan mode"));
        }
        let prompt = start.prompt.as_deref().map(sanitize_message);
        let prompt = prompt.filter(|prompt| !prompt.trim().is_empty());
        // As for a message: some agents run such a line themselves.
        if prompt.as_deref().is_some_and(runs_in_a_shell) && !self.agents.shell_input() {
            return Err(shell_input_off(
                "A prompt with a line starting with ! could be run as a shell command",
            ));
        }
        Ok(Checked { kind, plan, model: start.model.clone(), effort: start.effort.clone(), prompt })
    }

    /// Whether `kind` can be started at all: asked before a worktree is made
    /// for it.
    fn can_start(&self, kind: AgentKind, config: &AppConfig) -> Result<(), Failure> {
        if !self.options.is_installed(kind, config) {
            return Err(failure(
                StatusCode::CONFLICT,
                "agent_not_available",
                format!("{} was not found on this Mac", kind.default_label()),
            ));
        }
        match bypass_not_ruled_out(kind.as_str(), config) {
            Some(why) => Err(failure(StatusCode::CONFLICT, "bypass_refused", why)),
            None => Ok(()),
        }
    }

    /// Start an agent in the worktree at `path`, and give the lists a moment
    /// to hear of it.
    fn start(
        &self,
        control: &mut Control,
        path: &str,
        agent: Checked,
        request_id: &str,
        ended: &watch::Receiver<()>,
    ) -> Result<String, Failure> {
        if cut_off(ended) {
            return Err(session_over());
        }
        let launched = control.launch(LaunchAgentParams {
            agent: Some(agent.kind),
            prompt: agent.prompt,
            worktree: Some(path.to_owned()),
            model: agent.model,
            effort: agent.effort,
            plan_mode: agent.plan,
            refuse_bypass: true,
            request_id: Some(request_id.to_owned()),
            ..LaunchAgentParams::default()
        });
        let id = launched.map_err(launch_failure)?.id;
        let until = Instant::now() + HEARS_WITHIN;
        while self.hub.agent(&id).is_none() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(id)
    }

    // --- Making a worktree ---

    /// Make a worktree, and start an agent in it if one is asked for.
    pub fn create(&self, request: &CreateWorktreeRequest, ended: &watch::Receiver<()>) -> Outcome {
        checks::worktree_name(&request.name)?;
        if let Some(title) = &request.title {
            checks::title(title)?;
        }
        if let Some(branch) = &request.branch {
            checks::branch(&branch.name)?;
        }
        let agent = request.agent.as_ref().map(|agent| self.check(agent)).transpose()?;
        let repos = self.options.manager().repos();
        let Some(repo) = repos.into_iter().find(|repo| repo.id == request.repo_id) else {
            return Err(failure(
                StatusCode::NOT_FOUND,
                "repository_not_found",
                "Tempest has no repository with this id",
            ));
        };
        let client = self.agents.connect()?;
        let mut control = self.control(client.clone());
        if let Some(agent) = &agent {
            self.can_start(agent.kind, control.manager().config())?;
        }
        // The disk may not tell upper case from lower.
        let name = request.name.to_lowercase();
        // Two requests for one name: git would fail the second, which would
        // then find the first's worktree and take it for its own.
        let _making = Making::begin(&self.making, (repo.id.clone(), name.clone()))?;
        let made = |control: &mut Control| {
            let all = control.manager().all_worktrees();
            all.into_iter()
                .find(|other| other.repo_path == repo.path && other.name.to_lowercase() == name)
        };
        if made(&mut control).is_some() {
            return Err(worktree_exists());
        }
        if let Some(BranchChoice { name, existing }) = &request.branch {
            let manager = control.manager();
            if *existing {
                let known = manager.local_branches(&repo.id).contains(name)
                    || manager.branch_options(&repo.id).iter().any(|branch| branch.name == *name);
                if !known {
                    return Err(failure(
                        StatusCode::NOT_FOUND,
                        "branch_not_found",
                        "This repository has no branch with that name",
                    ));
                }
            } else if repo.vcs_type == VcsType::Jj {
                return Err(bad("A new Jujutsu workspace has no branch to name"));
            }
        }
        if cut_off(ended) {
            return Err(session_over());
        }
        let created = control.create_worktree(CreateWorktreeParams {
            name: request.name.clone(),
            title: request.title.clone(),
            repo: Some(repo.path.clone()),
            branch: request.branch.as_ref().map(|branch| branch.name.clone()),
            use_existing_branch: request.branch.as_ref().is_some_and(|branch| branch.existing),
            place: Some("here".to_owned()),
            ..CreateWorktreeParams::default()
        });
        let created = match created {
            Ok(created) => created,
            Err(error) => {
                // git fails for a hook of the repository's too, once the
                // worktree is there. Whether it is all there is not known,
                // so no agent is put in it.
                let mut control = self.control(client.clone());
                let Some(worktree) = made(&mut control) else {
                    return Err(failure(
                        StatusCode::CONFLICT,
                        "create_failed",
                        clean(&error.message),
                    ));
                };
                self.hub.look_for_worktrees(&self.paths);
                return Ok(Started {
                    worktree_id: Some(worktree.id),
                    agent_error: agent.is_some().then(|| {
                        launch_failed(
                            "The worktree was made with an error, so no agent was started",
                        )
                    }),
                    notes: vec![clean(&error.message)],
                    ..Started::default()
                });
            }
        };
        // Every phone sees it from here on, before its agent.
        self.hub.look_for_worktrees(&self.paths);
        let made_at = created.worktree.path;
        let (id, path) = self.as_listed(created.worktree.id, made_at.clone());
        if path != made_at {
            // This one still knows it by the other path.
            control = self.control(client);
        }
        let notes = [created.prepare_script_error, created.title_note];
        let notes = notes.into_iter().flatten().chain(created.warnings);
        let mut started = Started {
            worktree_id: Some(id),
            notes: notes.map(|note| clean(&note)).collect(),
            ..Started::default()
        };
        if let Some(agent) = agent {
            match self.start(&mut control, &path, agent, &request.request_id, ended) {
                Ok(id) => started.agent_id = Some(id),
                Err(error) => started.agent_error = Some(error),
            }
        }
        Ok(started)
    }

    /// Agent control for the user: a caller that is no agent, so that a
    /// prompt gets no header and a title is the user's own.
    fn control(&self, client: HcClient) -> Control {
        let caller = Caller { cwd: "/".into(), ..Caller::default() };
        let mut control = Control::new(client, self.paths.clone(), caller);
        control.hook_binary = self.programs.hook.clone();
        control.mcp_binary = self.programs.tempest.clone();
        control.mcp_hint = control.mcp_binary.is_some();
        control.hc_session = Some(self.session.clone());
        control
    }
}

fn control_kind(kind: api::AgentKind) -> AgentKind {
    match kind {
        api::AgentKind::Claude => AgentKind::Claude,
        api::AgentKind::Codex => AgentKind::Codex,
        api::AgentKind::Pi => AgentKind::Pi,
        api::AgentKind::Antigravity => AgentKind::Antigravity,
        api::AgentKind::Vibe => AgentKind::Vibe,
    }
}

fn bad(message: &str) -> Failure {
    failure(StatusCode::BAD_REQUEST, "bad_request", message)
}

fn no_worktree() -> Failure {
    failure(StatusCode::NOT_FOUND, "worktree_not_found", "Tempest has no worktree with this id")
}

fn worktree_exists() -> Failure {
    failure(
        StatusCode::CONFLICT,
        "worktree_exists",
        "This repository has a worktree with that name",
    )
}

fn launch_failed(message: &str) -> Failure {
    failure(StatusCode::CONFLICT, "launch_failed", message)
}

fn unknown() -> Failure {
    delivery_unknown("It may or may not have been started")
}

/// What an error of `Control::launch`'s means.
fn launch_failure(error: ControlError) -> Failure {
    if error.agent_may_be_running {
        return delivery_unknown("The agent may or may not have started");
    }
    match error.code.as_str() {
        "bypass_refused" => failure(StatusCode::CONFLICT, "bypass_refused", clean(&error.message)),
        "worktree_not_found" | "workspace_not_found" => no_worktree(),
        _ => launch_failed(&clean(&error.message)),
    }
}

/// An error or a script's output, as text a phone can show.
fn clean(message: &str) -> String {
    let hidden = tempest_core::redact::without_secrets_in_output(message);
    sanitize_message(&hidden).trim().chars().take(MAX_MESSAGE).collect()
}
