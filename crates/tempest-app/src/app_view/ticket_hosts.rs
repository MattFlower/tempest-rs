//! The hosts automatic pickup can give a ticket to.
//!
//! A ticket labelled with an operating system (`macos`, `linux`,
//! `windows`: [`HostOs`]) is only worked on where that system runs. One
//! this Mac cannot take goes to a connected host that takes new worktrees
//! and runs it, or is left alone, unclaimed, until there is one. One this
//! Mac can take stays here while this Mac is under its placement limits;
//! when this Mac is busy, a connected host that takes new worktrees, runs
//! an allowed system (this Mac's when unlabelled, or any labelled system),
//! has the agent and has room takes it, falling back to this Mac if none
//! can. A repository's settings can keep its tickets to some of those hosts,
//! or off them all ([`AutomaticHosts`]). What a host runs is what checking its
//! helpers says; nobody configures it. One that runs Windows needs Git for Windows as well
//! ([`tempest_hc::windows`]).
//!
//! [`TicketHosts`] is made on the main thread for one poll and used off it.
//! Nothing here knows the app's state; `AppCore::ticket_hosts` hands over what
//! it needs.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use futures::channel::mpsc::UnboundedSender;
use parking_lot::Mutex;
use tempest_control::host_images::HostImageFolder;
use tempest_control::placement::{ReservationGuard, candidate_hosts, candidates_in, snapshot};
use tempest_control::service::Control;
use tempest_control::windows_agent;
use tempest_core::config::{AutomaticHosts, AutomaticHostsMode, Paths, RepoSettings};
use tempest_core::host_helpers::HostHelperPaths;
use tempest_core::host_os::HostOs;
use tempest_core::host_worktrees::{
    self, Cloned, HostRemoval, HostRunner, RemoteId, RepoProbe, StartHostWorktree, TakenNames,
};
use tempest_core::hosts::{self, HostFolder, HostFolders, HostListing, HostRepo};
use tempest_core::issue::{
    DownloadedImages, IssueDetail, IssueLinkStore, LinkedIssue, SavedImages, one_line,
    unique_issue_names,
};
use tempest_core::move_to_host::same_endpoint;
use tempest_core::placement::{self, PlacementConfig};
use tempest_core::types::AgentKind;
use tempest_core::vcs::BranchAt;
use tempest_core::worktree::{SourceRepo, Worktree, WorktreeManager};
use tempest_hc::windows::needs_git;
use tempest_hc::{HcClient, HcError, Machine};

/// Why a ticket waits when herdr-core did not list the hosts, or not so that
/// this version can read it.
const HOSTS_NOT_LISTED: &str = "herdr-core did not say which hosts are connected";

/// Whether a ticket that asks for `systems` can be worked on on this Mac.
pub(super) fn runs_here(systems: &[HostOs]) -> bool {
    systems.is_empty() || HostOs::local().is_some_and(|os| systems.contains(&os))
}

/// The systems a host must run to take a ticket that asks for `systems`.
/// Without labels, only hosts running this Mac's system count.
fn host_systems(systems: &[HostOs]) -> Vec<HostOs> {
    if systems.is_empty() { HostOs::local().into_iter().collect() } else { systems.to_vec() }
}

/// Whether a worktree's path is on a host.
pub(super) fn is_on_host(worktree_path: &str) -> bool {
    hosts::is_host_path(worktree_path)
}

/// What an agent in the worktree at `path` is given to reach this Mac's
/// ssh-agent with, when it is on a host that agent is forwarded to: it has
/// to push its work.
pub(super) fn host_env(worktree_path: &str) -> BTreeMap<String, String> {
    hosts::parse_host_path(worktree_path)
        .map(|(machine, _)| tempest_host_fs::agent_env(machine))
        .unwrap_or_default()
}

/// Forget on disk which issues worktrees were for, unless another worktree
/// has since been made at the same path for another issue. Returns the paths
/// that have none now.
pub(super) fn forget_links(paths: &Paths, gone: &[(String, LinkedIssue)]) -> Vec<String> {
    let mut forgotten = Vec::new();
    let saved = IssueLinkStore::update_if_changed(paths, |links| {
        let mut changed = false;
        for (path, issue) in gone {
            changed |= links.get(path) == Some(issue) && links.remove(path);
            if links.get(path).is_none() {
                forgotten.push(path.clone());
            }
        }
        changed
    });
    if let Err(error) = saved {
        eprintln!("tempest: could not forget issues of worktrees on hosts: {error}");
        return Vec::new();
    }
    forgotten
}

/// Runs programs on the machine it is given.
pub(super) type RunnerOn = Box<dyn Fn(&str) -> Box<dyn HostRunner> + Send>;

/// Which machine a name leads to: its target, and its core's own id.
pub(super) type Identity = (String, String);

fn identity_of(machine: &Machine) -> Identity {
    (machine.target.clone(), machine.id.clone())
}

/// A clone made on a host, and the machine its name led to then.
pub(super) struct MadeClone {
    pub repo: HostRepo,
    pub on: Identity,
}

/// A clone Tempest began making on a host for a ticket, kept on disk until
/// either the launch is on record or the clone is saved in `hosts.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PendingHostClone {
    pub machine: String,
    pub machine_target: String,
    pub machine_id: String,
    pub path: String,
    pub remote_fingerprint: String,
    pub origin: RemoteId,
    pub managed: bool,
}

/// A worktree Tempest began making for a ticket, before its launch was on
/// record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PendingWorktree {
    pub path: String,
    pub branch: String,
    /// The commit `branch` was started at, so crash recovery deletes the branch
    /// only if no new commit was made on it.
    pub branch_at: Option<String>,
    pub host_repo: Option<String>,
    pub machine_target: Option<String>,
    pub machine_id: Option<String>,
    pub made_from: MadeFrom,
}

/// A host clone discovered on disk after a previous run ended while cloning
/// or making a worktree, ready to be saved to `hosts.json`.
pub(super) struct AdoptedClone {
    pub made: MadeClone,
    pub listed: Option<HostListing>,
    pub claim_id: String,
    pub clone_path: String,
}

/// What happened when checking an unrecorded worktree left by an earlier run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum PendingWorktreeOutcome {
    /// Removed, already gone, not ours, or its host was removed/replaced.
    /// `kept_branch` is set when the worktree was removed but its branch could
    /// not be deleted (for instance, because a new commit arrived on it).
    Cleared { kept_branch: Option<String> },
    /// A live agent is already running there, so leave both worktree and
    /// ticket alone.
    AgentRunning,
}

/// Callbacks invoked during [`TicketHosts::make_recording`] right before long
/// mutating operations on a host so the caller can persist recovery state
/// beforehand.
pub(super) trait MakeProgress {
    fn before_clone(&mut self, clone: PendingHostClone) -> Result<(), String> {
        let _ = clone;
        Ok(())
    }

    fn clone_not_made(&mut self, machine: &str, path: &str) {
        let _ = (machine, path);
    }

    fn clone_made(&mut self, machine: &str, planned: &str, actual: &str) {
        let _ = (machine, planned, actual);
    }

    fn before_worktree(&mut self, worktree: PendingWorktree) -> Result<(), String> {
        let _ = worktree;
        Ok(())
    }
}

#[cfg(test)]
struct NoProgress;
#[cfg(test)]
impl MakeProgress for NoProgress {}

enum CheckoutError {
    Host(String),
    CannotRecord(String),
}

/// What [`TicketHosts`] is made of.
pub(super) struct TicketHostsParts {
    /// herdr-core, when it runs.
    pub core: Option<(HcClient, RunnerOn)>,
    pub manager: Arc<Mutex<WorktreeManager>>,
    pub paths: Paths,
    pub config: PlacementConfig,
    pub folders: HostFolders,
    /// The hosts the repository's settings let tickets go to.
    pub allowed: AutomaticHosts,
    pub repo: SourceRepo,
    /// The agent the tickets are given to.
    pub agent: AgentKind,
    /// What each host runs, as far as it is known.
    pub systems: HashMap<String, (Identity, HostOs)>,
    /// The worktrees of the repository on hosts.
    pub own: Vec<String>,
    /// Takes each clone made on a host, to be saved.
    pub made_clones: UnboundedSender<MadeClone>,
}

/// The hosts, as one repository's poll sees them.
pub(super) struct TicketHosts {
    core: Option<(HcClient, RunnerOn)>,
    manager: Arc<Mutex<WorktreeManager>>,
    paths: Paths,
    config: PlacementConfig,
    folders: RefCell<HostFolders>,
    allowed: AutomaticHosts,
    repo: SourceRepo,
    agent: AgentKind,
    /// Whether each host asked so far has that agent, or why that is not known.
    has_agent: RefCell<HashMap<String, Result<bool, String>>>,
    systems: RefCell<HashMap<String, (Identity, HostOs)>>,
    /// The worktrees of the repository on hosts, with those this poll made.
    own: RefCell<Vec<String>>,
    /// The worktrees that a launch on record is for, and whether each is the
    /// repository's ([`Self::count_launches`]).
    launched: RefCell<HashMap<String, bool>>,
    /// Hosts where no worktree of the repository could be made in this poll.
    unfit: RefCell<HashSet<String>>,
    made_clones: UnboundedSender<MadeClone>,
}

/// Where a ticket is to be worked on, holding its machine's room until a
/// worktree is made or this is dropped.
pub(super) enum TicketTarget {
    Here(ReservationGuard),
    Host(TicketPlace),
}

impl TicketTarget {
    /// Whether it still suits a ticket that now asks for `systems`.
    pub fn suits(&self, systems: &[HostOs]) -> bool {
        match self {
            Self::Here(_) => runs_here(systems),
            Self::Host(place) => place.suits(systems),
        }
    }
}

/// A host chosen for a ticket. Its room is held until this is dropped or a
/// worktree is made.
pub(super) struct TicketPlace {
    machine: String,
    /// The machine that name led to when it was chosen.
    identity: Identity,
    os: HostOs,
    reservation: ReservationGuard,
}

impl TicketPlace {
    /// Whether it still suits a ticket that now asks for `systems`.
    pub fn suits(&self, systems: &[HostOs]) -> bool {
        systems.is_empty() || systems.contains(&self.os)
    }
}

/// The repository's clone on a host.
struct Checkout {
    main: String,
    /// What was found there when it was accepted for the ticket.
    accepted: RepoProbe,
    /// Whether it had to be cloned; none if it was known of.
    cloned: Option<Cloned>,
    taken: TakenNames,
}

/// A worktree on a host that is being deleted, with what was known of it here
/// when that began.
pub(super) struct HostDeletion {
    pub folder: HostFolder,
    /// The main checkout of its repository there.
    pub repo: String,
    pub path: String,
    /// The path git has for it, which is the one that is deleted.
    pub by_git: String,
    /// The issue it was for, and the repository here whose it was.
    pub linked: Option<LinkedIssue>,
    pub local_repo: Option<String>,
    pub settings: RepoSettings,
    pub trackers: tempest_linear::Providers,
    pub paths: Paths,
    pub asked_at: Instant,
}

/// How that went.
pub(super) struct HostDeleted {
    /// As [`host_worktrees::remove_worktree`] says.
    pub removed: Result<Option<String>, String>,
    /// What its repository has now.
    pub listed: Result<HostListing, String>,
    /// It was not deleted, but is gone together with its repository.
    pub is_gone: bool,
    pub unlinked_at: Instant,
    pub ticket_warning: Option<String>,
    /// A ticket moved to Done.
    pub done_ticket: Option<LinkedIssue>,
}

impl HostDeletion {
    /// Delete it there, and see to its issue here. Not on the main thread.
    pub(super) fn run(
        &self,
        runner: &dyn HostRunner,
        removal: HostRemoval,
        delete_branch: Option<&BranchAt>,
    ) -> HostDeleted {
        let (repo, there) = (&self.repo, &self.by_git);
        let removed = host_worktrees::remove_worktree(runner, repo, there, removal, delete_branch);
        // If another issue is there by now, only what was known before goes.
        let mut unlinked_at = self.asked_at;
        let (ticket_warning, done_ticket) = if removed.is_ok() {
            placement::release_worktree(&self.paths, &self.path);
            if let Some(linked) = &self.linked
                && !forget_links(&self.paths, &[(self.path.clone(), linked.clone())]).is_empty()
            {
                unlinked_at = Instant::now();
            }
            let (linked, name) = (self.linked.clone(), &self.folder.name);
            tempest_linear::finish_issue(&self.trackers, &self.settings, linked, name)
        } else {
            (None, None)
        };
        let listed = host_worktrees::list_worktrees(runner, repo);
        // Its repository can be gone too, and then lists nothing.
        let is_gone = removed.is_err()
            && listed.is_err()
            && host_worktrees::is_gone_with_repo(runner, repo, there);
        HostDeleted { removed, listed, is_gone, unlinked_at, ticket_warning, done_ticket }
    }
}

/// A repository on a host and its working copies there, for the sidebar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct KeptOnHost {
    pub repo: HostRepo,
    /// The machine (`target`, `id`) that produced this listing, so saving it
    /// binds to that exact machine even if the name has moved by then.
    pub on: Identity,
    /// The address of its remote there, to be compared: `repo` is saved, and
    /// has only what the address comes to.
    pub remote: Option<String>,
    /// The remote the clone itself was found to have. The one in `repo` is left
    /// out where the one on record is to stay, and `remote` can be one that only
    /// the worktree has.
    pub clone_remote: Option<RemoteId>,
    pub listed: HostListing,
}

/// What tells the clone a worktree on a host was made in from another one that
/// has been put at its path since.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct MadeFrom {
    /// The fingerprint of its remote.
    pub remote: Option<String>,
    /// The commit the worktree was made at, if it had no remote it could be
    /// known by.
    pub commit: Option<String>,
    /// Where the clone is, if Tempest made it for the worktree.
    pub new_clone: Option<String>,
}

impl MadeFrom {
    /// A clone of the remote at `url`.
    pub fn remote(url: &str) -> MadeFrom {
        MadeFrom { remote: Some(host_worktrees::remote_fingerprint(url)), ..Default::default() }
    }

    /// Whether `clone` is the one Tempest made for the worktree. By now it can
    /// be another, put there or elsewhere by the user, and that one is not
    /// Tempest's.
    fn is_new_clone(&self, clone: &RepoProbe) -> bool {
        self.new_clone.as_ref() == Some(&clone.main)
            && clone.origin.as_ref().is_some_and(|remote| {
                self.remote.as_ref() == Some(&host_worktrees::remote_fingerprint(remote))
            })
    }
}

/// What became of a worktree an earlier run made on a host.
pub(super) enum Found<T = KeptOnHost> {
    Kept(T),
    /// Its folder is no longer there.
    Gone,
    /// It cannot be taken for the repository's any more, and why.
    NotOurs(String),
}

/// A worktree made on a host for a ticket.
pub(super) struct HostTicketWorktree {
    /// Its `ssh://` path.
    pub path: String,
    /// As of when it was made ([`TicketHosts::list_again`]).
    pub kept: KeptOnHost,
    folder: String,
    branch: Option<BranchAt>,
    pub made_from: MadeFrom,
    /// When its ticket was saved in `issue-links.json`, unless that failed.
    pub linked_at: Option<Instant>,
    /// What the user is told about how it was made.
    pub notes: Vec<String>,
}

impl HostTicketWorktree {
    pub fn branch_name(&self) -> Option<&str> {
        self.branch.as_ref().map(|branch| branch.name.as_str())
    }
}

/// Why a ticket got no worktree on a host.
pub(super) enum NotMade<W> {
    /// `what` came in its way while the host was at work. The worktree and
    /// its branch are gone again, unless `left` says what could not be, after
    /// what went wrong on the hosts tried before.
    InTheWay { what: W, left: Option<String> },
    /// No host got as far as starting a worktree: if the ticket can run here,
    /// this Mac may still take it.
    BeforeStart(String),
    /// Making the worktree on a host had already begun, so it may exist there.
    Failed(String),
    /// Tempest could not persist its recovery record on this Mac before
    /// starting the clone or worktree, so nothing more should be claimed.
    CannotRecord(String),
}

impl<W> From<String> for NotMade<W> {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

impl TicketHosts {
    pub fn new(parts: TicketHostsParts) -> TicketHosts {
        let TicketHostsParts {
            core,
            manager,
            paths,
            config,
            folders,
            allowed,
            repo,
            agent,
            systems,
            own,
            made_clones,
        } = parts;
        TicketHosts {
            core,
            manager,
            paths,
            config,
            folders: RefCell::new(folders),
            allowed,
            repo,
            agent,
            has_agent: RefCell::default(),
            systems: RefCell::new(systems),
            own: RefCell::new(own),
            launched: RefCell::default(),
            unfit: RefCell::default(),
            made_clones,
        }
    }

    fn core(&self) -> Result<&(HcClient, RunnerOn), String> {
        self.core.as_ref().ok_or_else(|| "herdr-core is not running".to_owned())
    }

    fn runner(&self, machine: &str) -> Result<Box<dyn HostRunner>, String> {
        Ok((self.core()?.1)(machine))
    }

    /// A runner pinned to `expected` (`target`, `id`) for `machine`, verifying
    /// with herdr-core before every command so a listing or worktree operation
    /// can never run on a replacement machine and get stamped with `expected`.
    fn runner_pinned(
        &self,
        machine: &str,
        expected: &Identity,
    ) -> Result<Box<dyn HostRunner>, String> {
        let (client, make_runner) = self.core()?;
        Ok(Box::new(PinnedRunner {
            inner: make_runner(machine),
            client: client.clone(),
            machine: machine.to_owned(),
            expected: expected.clone(),
        }))
    }

    /// The machine a name leads to now, if it leads to one; `Err` if
    /// herdr-core did not say.
    fn identity(&self, client: &HcClient, name: &str) -> Result<Option<Identity>, HcError> {
        Ok(client.machine_list()?.named(name)?.map(identity_of))
    }

    /// Count worktrees with a launch on record as kept, each given with whether
    /// it is the repository's. An earlier run can have ended before it listed
    /// them, and agents may be at work there.
    pub fn count_launches(&self, launches: impl IntoIterator<Item = (String, bool)>) {
        self.launched.borrow_mut().extend(launches);
    }

    /// Stop counting a worktree for its launch, which is given up.
    pub fn forget_launch(&self, path: &str) {
        self.launched.borrow_mut().remove(path);
    }

    /// The repository's worktrees on hosts, as `ssh://` paths, each once.
    pub fn own_worktrees(&self) -> Vec<String> {
        let mut own = self.own.borrow().clone();
        for (path, is_own) in self.launched.borrow().iter() {
            if *is_own && !own.contains(path) {
                own.push(path.clone());
            }
        }
        own
    }

    /// Whether a worktree on a host is one Tempest still keeps.
    pub fn keeps(&self, path: &str) -> bool {
        self.folders.borrow().find(path).is_some()
            || self.own.borrow().iter().any(|own| own == path)
            || self.launched.borrow().contains_key(path)
    }

    /// Record a clone adopted during startup recovery so the rest of this poll
    /// uses it immediately.
    pub fn remember_adopted_clone(&self, repo: HostRepo) {
        let (machine, path) = (repo.machine.clone(), repo.path.clone());
        let mut folders = self.folders.borrow_mut();
        folders.add_repo(repo);
        folders.prefer_repo(&machine, &path);
    }

    /// Adopt a host clone left by an interrupted claim, if it finished cloning
    /// and is not yet in `hosts.json`.
    pub fn adopt_pending_clone(
        &self,
        clone: &PendingHostClone,
    ) -> Result<Option<(MadeClone, Option<HostListing>)>, String> {
        let (client, runner_on) = self.core()?;
        let folders = self.folders.borrow().clone();
        let adopted =
            adopt_pending_clone_with(client, runner_on, &folders, clone, Some(&self.repo.path))?;
        if let Some((made, _)) = &adopted {
            self.remember_adopted_clone(made.repo.clone());
        }
        Ok(adopted)
    }

    /// Remove an unrecorded worktree on a host left by an interrupted claim,
    /// verifying it belongs to this repository and has no live agent.
    pub fn discard_pending_worktree(
        &self,
        wt: &PendingWorktree,
        control: Option<&Control>,
    ) -> Result<PendingWorktreeOutcome, String> {
        let (client, runner_on) = self.core()?;
        let local_origin = self.manager.lock().origin_url(&self.repo.path);
        discard_pending_worktree_with(
            client,
            runner_on,
            &self.paths,
            wt,
            local_origin.as_deref(),
            control,
        )
    }

    /// The repository's clone on `machine`, if it has one there; `Err` says why
    /// it cannot be worked on there. A clone that is already another local
    /// repository's stays that one's: its worktrees count against that
    /// repository's limit and follow its settings. Nobody is there to ask
    /// whether the machine may be given what may be a token.
    fn clone_on(&self, machine: &str, origin: Option<&str>) -> Result<Option<HostRepo>, String> {
        let runner = self.runner(machine)?;
        let folders = self.folders.borrow();
        let known =
            host_worktrees::clone_to_use(&*runner, &folders, machine, &self.repo.path, origin)?;
        if let Some(clone) = known {
            self.check_is_ours(clone)?;
            return Ok(Some(clone.clone()));
        }
        check_may_clone(machine, origin)?;
        Ok(None)
    }

    fn check_is_ours(&self, clone: &HostRepo) -> Result<(), String> {
        let is_ours = clone.local_repo.as_ref().is_none_or(|local| *local == self.repo.path);
        is_ours.then_some(()).ok_or_else(|| {
            format!(
                "the clone of this repository on {} belongs to another repository in the sidebar \
                 with the same remote",
                one_line(&clone.machine)
            )
        })
    }

    /// What a host runs, asking it if that is not known yet of the machine
    /// its name leads to `now`. None if no ticket can ask for that system;
    /// `Err` if it did not say.
    fn system_of(
        &self,
        client: &HcClient,
        name: &str,
        now: &Identity,
    ) -> Result<Option<HostOs>, String> {
        if let Some(os) = self.known_system(name, now) {
            return Ok(Some(os));
        }
        let version = env!("CARGO_PKG_VERSION");
        let os = tempest_host_fs::probe_host_helpers(client, name, version)?.os();
        if let Some(os) = os {
            self.systems.borrow_mut().insert(name.to_owned(), (now.clone(), os));
        }
        Ok(os)
    }

    /// What the machine that `name` leads to `now` runs, if that is known.
    fn known_system(&self, name: &str, now: &Identity) -> Option<HostOs> {
        let systems = self.systems.borrow();
        systems.get(name).filter(|(known, _)| known == now).map(|(_, os)| *os)
    }

    /// Whether a host has the agent the tickets are given to; `Err` if it does
    /// not say, or could not be worked on for another reason. Asked once a
    /// poll: it may be installed before the next one.
    fn has_agent(&self, machine: &str) -> Result<bool, String> {
        if let Some(known) = self.has_agent.borrow().get(machine) {
            return known.clone();
        }
        let answer = self.look_for_agent(machine);
        self.has_agent.borrow_mut().insert(machine.to_owned(), answer.clone());
        answer
    }

    /// Looks where a launch would (`prepare_host_agent_launch_with`).
    fn look_for_agent(&self, machine: &str) -> Result<bool, String> {
        let (client, _) = self.core()?;
        let on_windows =
            self.systems.borrow().get(machine).is_some_and(|(_, os)| *os == HostOs::Windows);
        // Cygwin is Windows too, and has a shell of its own.
        let windows = match on_windows {
            true => client.windows_machine(machine).map_err(|error| error.to_string())?,
            false => None,
        };
        let agent = self.agent;
        let Some(windows) = windows else {
            return self.posix_has_agent(machine).ok_or_else(|| {
                let agent = agent.default_label();
                format!("{machine} did not say whether {agent} is installed there")
            });
        };
        if windows.git_root.is_none() {
            return Err(needs_git(machine));
        }
        let program = hosts::host_agent_program(agent.as_str()).unwrap_or(agent.as_str());
        let argv = windows_agent::find_argv(program);
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let out = self.runner(machine)?.run(&argv, None, windows_agent::WITHIN)?;
        let code = out.code.filter(|_| !out.truncated);
        Ok(windows_agent::read_found(machine, agent, code, &out.stdout)?.is_some())
    }

    fn posix_has_agent(&self, machine: &str) -> Option<bool> {
        let look = |bin_dir: Option<&str>| {
            let argv = hosts::host_agent_probe_argv(self.agent.as_str(), bin_dir)?;
            let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
            let runner = self.runner(machine).ok()?;
            match runner.run(&argv, None, host_worktrees::QUICK).ok()?.code {
                Some(0) => Some(true),
                Some(hosts::NO_HOST_AGENT) => Some(false),
                _ => None,
            }
        };
        if look(None)? {
            return Some(true);
        }
        // With its helpers ready, a launch looks where they are too.
        let (client, _) = self.core().ok()?;
        let version = env!("CARGO_PKG_VERSION");
        let helpers = tempest_host_fs::probe_host_helpers(client, machine, version).ok()?;
        if !helpers.is_ready() {
            return Some(false);
        }
        look(Some(&HostHelperPaths::from_home(helpers.home())?.bin_dir()))
    }

    /// Hold room on this Mac until a worktree is made or this is dropped.
    /// Reserves nothing when herdr-core is not running.
    pub fn reserve_here(&self) -> ReservationGuard {
        let id = self
            .core
            .is_some()
            .then(|| {
                placement::place(
                    &self.paths,
                    &placement::Snapshot::default(),
                    &placement::Want::Here,
                )
                .reservation
            })
            .flatten();
        ReservationGuard::new(&self.paths, id)
    }

    fn reserve_here_with(&self, snapshot: &placement::Snapshot) -> ReservationGuard {
        let placed = placement::place(&self.paths, snapshot, &placement::Want::Here);
        ReservationGuard::new(&self.paths, placed.reservation)
    }

    /// Choose where a ticket that can run here goes, holding its machine's
    /// room until the worktree is made or this is dropped.
    ///
    /// While this Mac is under its placement limits (or for a repository that
    /// cannot have worktrees on hosts), it stays here and no host is measured.
    /// When this Mac is busy, a connected host that takes work, that the
    /// repository may use, that runs an allowed system, has the agent and has
    /// room takes it; if none can, it stays here.
    pub fn place_or_here(&self, systems: &[HostOs]) -> TicketTarget {
        let Some((client, _)) = &self.core else {
            return TicketTarget::Here(ReservationGuard::new(&self.paths, None));
        };
        if !self.repo.can_have_host_worktrees() {
            return TicketTarget::Here(self.reserve_here());
        }
        let here = snapshot(client, &self.config, &self.folders.borrow(), &[]);
        if let Some(placed) = placement::place_here_if_free(&self.paths, &here) {
            return TicketTarget::Here(ReservationGuard::new(&self.paths, placed.reservation));
        }
        match self.place(systems) {
            Ok(place) => TicketTarget::Host(place),
            Err(_) => TicketTarget::Here(self.reserve_here_with(&here)),
        }
    }

    /// Choose a host that runs one of `systems` (or this Mac's system when
    /// `systems` is empty), and hold its room. `Err` says why the ticket has
    /// to wait.
    pub fn place(&self, systems: &[HostOs]) -> Result<TicketPlace, String> {
        let asked = host_systems(systems);
        let names = HostOs::names(&asked);
        // First: no host would be used, whatever else is in the way.
        match self.allowed.mode {
            AutomaticHostsMode::ThisMac => {
                let why = "Repository Settings keep this repository's work on this Mac";
                return Err(why.to_owned());
            }
            AutomaticHostsMode::Selected if self.allowed.hosts.is_empty() => {
                return Err("no host is selected in Repository Settings".to_owned());
            }
            _ => {}
        }
        let (client, _) = self.core()?;
        if !self.repo.can_have_host_worktrees() {
            return Err(
                "a Jujutsu repository needs a .git folder beside .jj to have worktrees on \
                        hosts"
                    .to_owned(),
            );
        }
        let origin = self.manager.lock().origin_url(&self.repo.path);
        if origin.is_none()
            && self.folders.borrow().repos_linked_to(&self.repo.path).next().is_none()
        {
            return Err("this repository has no remote for a host to clone it from".to_owned());
        }
        let fit = |machine: &str| !self.unfit.borrow().contains(machine);
        let which = |machine: &Machine| (machine.name.clone(), identity_of(machine));
        // What each machine asked said that it runs. Its name can lead to another
        // one by the next answer, which is then asked as well.
        let mut said: HashMap<(String, Identity), Result<Option<HostOs>, String>> = HashMap::new();
        // A host can take a while to say it, and others can connect or be lost
        // meanwhile. So herdr-core is asked again after each, until there is none
        // left to ask: what it says last counts.
        let (last, more) = loop {
            let mut listed = client.machine_list().map_err(|_| HOSTS_NOT_LISTED)?;
            // It does not matter whether one that runs something else is connected.
            listed.machines.retain(|machine| match said.get(&which(machine)) {
                Some(Ok(os)) => os.is_some_and(|os| asked.contains(&os)),
                _ => true,
            });
            let (connected, more) =
                candidates_in(&listed, &self.folders.borrow(), &self.allowed, &fit);
            // A name listed twice is not that of a host twice.
            let is_one = |it: &Machine| it.is_connected() && connected.contains(&it.name);
            listed.machines.retain(is_one);
            let mut machines = listed.machines.iter();
            let Some(next) = machines.find(|machine| !said.contains_key(&which(machine))) else {
                break (listed.machines, more);
            };
            said.insert(which(next), self.system_of(client, &next.name, &identity_of(next)));
        };
        let not_listed = more.then(|| HOSTS_NOT_LISTED.to_owned());
        let mut able: BTreeMap<String, (Identity, HostOs)> = BTreeMap::new();
        // Any of these may be the one the ticket needs.
        let mut did_not_say = Vec::new();
        for machine in last {
            match said.get(&which(&machine)) {
                Some(Ok(Some(os))) => {
                    able.insert(machine.name.clone(), (identity_of(&machine), *os));
                }
                _ => did_not_say.push(machine.name),
            }
        }
        let mut why_not = None;
        able.retain(|machine, _| match self.clone_on(machine, origin.as_deref()) {
            Ok(_) => true,
            Err(why) => {
                why_not.get_or_insert(why);
                false
            }
        });
        if able.is_empty() {
            let unsure = (!did_not_say.is_empty()).then(|| no_system_said(&did_not_say));
            let why = why_not.or(unsure).or(not_listed);
            return Err(why.unwrap_or_else(|| match self.allowed.mode {
                AutomaticHostsMode::Selected => format!(
                    "no {names} host allowed for this repository (Repository Settings) is \
                     connected and takes new worktrees (Settings → SSH Hosts)"
                ),
                _ => {
                    format!("no connected {names} host takes new worktrees (Settings → SSH Hosts)")
                }
            }));
        }
        let mut machines: Vec<String> = able.keys().cloned().collect();
        // An agent that is not there would leave a claimed ticket to nobody.
        let suited = machines.clone();
        machines.retain(|machine| self.has_agent(machine) == Ok(true));
        if machines.is_empty() {
            let agent = self.agent.default_label();
            let unsure = suited.iter().find_map(|machine| self.has_agent(machine).err());
            return Err(unsure.unwrap_or_else(|| {
                format!("{agent} is not installed on {}", suited.join(" or "))
            }));
        }
        let measured = snapshot(client, &self.config, &self.folders.borrow(), &machines);
        let placed = placement::place_on_host(&self.paths, &measured)
            .ok_or_else(|| self.why_no_room(client, &machines, &asked))?;
        let reservation = ReservationGuard::new(&self.paths, placed.reservation);
        let machine = placed.placement.machine().unwrap_or_default().to_owned();
        let (identity, os) = able.remove(&machine).ok_or("no host was chosen")?;
        Ok(TicketPlace { machine, identity, os, reservation })
    }

    /// Why a ticket that `machines` would suit has to wait for them. A host
    /// known to run one of the systems `asked` for, but that the repository's
    /// settings leave out, is named: it may well have room. None is asked
    /// anything for it, as the ticket may not wait for this at all
    /// ([`Self::place_or_here`]).
    fn why_no_room(&self, client: &HcClient, machines: &[String], asked: &[HostOs]) -> String {
        let left_out = |machine: &str| {
            !self.allowed.allows(machine)
                && self
                    .identity(client, machine)
                    .ok()
                    .flatten()
                    .and_then(|now| self.known_system(machine, &now))
                    .is_some_and(|os| asked.contains(&os))
        };
        let others =
            candidate_hosts(client, &self.folders.borrow(), &AutomaticHosts::default(), &left_out)
                .unwrap_or_default();
        let mut why = format!("{} busy, or did not answer", is_or_are(machines));
        if !others.is_empty() {
            let others: Vec<String> = others.iter().map(|machine| one_line(machine)).collect();
            why.push_str(&format!(", and Repository Settings leave out {}", others.join(" and ")));
        }
        why
    }

    /// Make the worktree for a ticket that asks for `systems`, on the host
    /// chosen for it or, where the repository cannot be had there, on another
    /// that suits it. [`NotMade::Failed`] says what went wrong on each host
    /// tried, a line or more for each. Once making the worktree has begun no
    /// other host is tried: it may be there, whatever went wrong after.
    ///
    /// It is not prepared yet: that can take minutes too, and the agent it is
    /// for is to be put on record first ([`Self::prepare`]).
    ///
    /// This can take minutes, and others can make worktrees meanwhile. So
    /// `in_the_way` is asked, with the repository's worktrees here, whether
    /// the ticket may still have this one before it is linked to it.
    #[cfg(test)]
    pub fn make<W>(
        &self,
        place: TicketPlace,
        systems: &[HostOs],
        detail: &IssueDetail,
        in_the_way: impl FnOnce(&[Worktree]) -> Option<W>,
    ) -> Result<HostTicketWorktree, NotMade<W>> {
        self.make_recording(place, systems, detail, in_the_way, &mut NoProgress)
    }

    /// Like [`Self::make`], notifying `progress` before cloning or starting
    /// `git worktree add` so recovery state is persisted beforehand.
    pub fn make_recording<W>(
        &self,
        mut place: TicketPlace,
        systems: &[HostOs],
        detail: &IssueDetail,
        in_the_way: impl FnOnce(&[Worktree]) -> Option<W>,
        progress: &mut impl MakeProgress,
    ) -> Result<HostTicketWorktree, NotMade<W>> {
        let mut errors = Vec::new();
        let checkout = loop {
            match self.checkout_on(&place, progress) {
                Ok(checkout) => break checkout,
                Err(CheckoutError::CannotRecord(error)) => {
                    return Err(NotMade::CannotRecord(error));
                }
                Err(CheckoutError::Host(error)) => {
                    errors.push(format!("{}: {error}", place.machine))
                }
            }
            self.unfit.borrow_mut().insert(place.machine.clone());
            // Its room is let go first: it may be what the next one lacks.
            drop(place);
            place = match self.place(systems) {
                Ok(next) => next,
                Err(_) => return Err(NotMade::BeforeStart(listed_errors(&errors))),
            };
        };
        self.make_in(place, checkout, detail, in_the_way, progress).map_err(|not_made| {
            let mut with_earlier = |error| {
                errors.push(error);
                listed_errors(&errors)
            };
            match not_made {
                NotMade::BeforeStart(error) => NotMade::BeforeStart(with_earlier(error)),
                NotMade::Failed(error) => NotMade::Failed(with_earlier(error)),
                NotMade::CannotRecord(error) => NotMade::CannotRecord(error),
                NotMade::InTheWay { what, left } => {
                    NotMade::InTheWay { what, left: left.map(with_earlier) }
                }
            }
        })
    }

    /// Find or make the repository's clone on the host chosen.
    fn checkout_on(
        &self,
        place: &TicketPlace,
        progress: &mut impl MakeProgress,
    ) -> Result<Checkout, CheckoutError> {
        let machine = &place.machine;
        if self.folders.borrow().is_another_machine(machine, &place.identity.0, &place.identity.1) {
            return Err(CheckoutError::Host("that name now leads to another machine".to_owned()));
        }
        let client = &self.core().map_err(CheckoutError::Host)?.0;
        let now = match self.identity(client, machine) {
            Ok(Some(now)) => now,
            Ok(None) => {
                return Err(CheckoutError::Host(
                    "that name leads to no machine any more".to_owned(),
                ));
            }
            Err(_) => {
                return Err(CheckoutError::Host(
                    "could not confirm which machine that name leads to".to_owned(),
                ));
            }
        };
        if now != place.identity {
            return Err(CheckoutError::Host("that name now leads to another machine".to_owned()));
        }
        let runner = self.runner_pinned(machine, &place.identity).map_err(CheckoutError::Host)?;
        let origin = self.manager.lock().origin_url(&self.repo.path);
        let known = match self.clone_on(machine, origin.as_deref()).map_err(CheckoutError::Host)? {
            Some(clone) => usable_clone(&*runner, &clone).map_err(CheckoutError::Host)?.cloned(),
            None => None,
        };
        // `start_worktree` looks again, but by then no other host is tried.
        let (main, accepted, cloned) = match known {
            Some(known) => {
                let accepted =
                    host_worktrees::probe_same_clone(&*runner, &known, origin.as_deref())
                        .map_err(CheckoutError::Host)?;
                (known.path, accepted, None)
            }
            None => {
                let url =
                    check_may_clone(machine, origin.as_deref()).map_err(CheckoutError::Host)?;
                let more: Vec<String> = {
                    let (own, launched) = (self.own.borrow(), self.launched.borrow());
                    own.iter().chain(launched.keys()).cloned().collect()
                };
                let place_info = {
                    let folders = self.folders.borrow();
                    place_to_clone_info(&*runner, &folders, machine, url, &more)
                        .map_err(CheckoutError::Host)?
                };
                let to = place_info.path;
                if let Some(on_record) = self.folders.borrow().repo_at(machine, &to) {
                    self.check_is_ours(on_record).map_err(CheckoutError::Host)?;
                }
                let planned_clone = (!place_info.exists).then(|| PendingHostClone {
                    machine: machine.clone(),
                    machine_target: place.identity.0.clone(),
                    machine_id: place.identity.1.clone(),
                    path: to.clone(),
                    remote_fingerprint: host_worktrees::remote_fingerprint(url),
                    origin: RemoteId::of_clone(&host_worktrees::without_sign_in(url)),
                    managed: true,
                });
                if let Some(clone) = planned_clone.clone() {
                    progress.before_clone(clone).map_err(CheckoutError::CannotRecord)?;
                }
                let (main, cloned) = match host_worktrees::ensure_checkout(&*runner, Some(url)) {
                    Ok((main, Cloned::New)) => {
                        if planned_clone.is_some() {
                            progress.clone_made(machine, &to, &main);
                        }
                        (main, Cloned::New)
                    }
                    Ok((main, Cloned::Found)) => {
                        if planned_clone.is_some() {
                            progress.clone_not_made(machine, &to);
                        }
                        (main, Cloned::Found)
                    }
                    Err(error) => {
                        if planned_clone.is_some() {
                            progress.clone_not_made(machine, &to);
                        }
                        return Err(CheckoutError::Host(error));
                    }
                };
                if cloned == Cloned::New {
                    // Saved now, not with the worktree: the clone stays when
                    // that cannot be made or is taken back, and would later be
                    // found as one Tempest did not make.
                    let repo = HostRepo {
                        machine: machine.clone(),
                        name: last_part(&main),
                        path: main.clone(),
                        local_repo: Some(self.repo.path.clone()),
                        // What git there was given.
                        origin: Some(RemoteId::of_clone(&host_worktrees::without_sign_in(url))),
                        managed: true,
                    };
                    let on = place.identity.clone();
                    let _ = self.made_clones.unbounded_send(MadeClone { repo, on });
                }
                let accepted = host_worktrees::probe_main_checkout(&*runner, &main)
                    .map_err(CheckoutError::Host)?;
                (main, accepted, Some(cloned))
            }
        };
        let taken = host_worktrees::taken_names(&*runner, &main).map_err(CheckoutError::Host)?;
        Ok(Checkout { main, accepted, cloned, taken })
    }

    /// Make the worktree in a clone, and link the ticket to it unless something
    /// is in the way by then.
    fn make_in<W>(
        &self,
        place: TicketPlace,
        checkout: Checkout,
        detail: &IssueDetail,
        in_the_way: impl FnOnce(&[Worktree]) -> Option<W>,
        progress: &mut impl MakeProgress,
    ) -> Result<HostTicketWorktree, NotMade<W>> {
        let TicketPlace { machine, identity, reservation, .. } = place;
        let Checkout { main, accepted, cloned, taken } = checkout;
        let runner = self.runner_pinned(&machine, &identity)?;
        let lowercase = |names: Vec<String>| -> HashSet<String> {
            names.into_iter().map(|name| name.to_ascii_lowercase()).collect()
        };
        let (name, branch) =
            unique_issue_names(detail, &lowercase(taken.worktrees), &lowercase(taken.branches));
        let is_new_clone = cloned == Some(Cloned::New);
        let planned_made_from = match &accepted.origin {
            Some(origin) => MadeFrom::remote(origin),
            None => MadeFrom {
                commit: host_worktrees::head_commit(&*runner, &main).ok(),
                ..Default::default()
            },
        };
        let mut record_error = None;
        let started = host_worktrees::start_worktree_with(
            &*runner,
            &StartHostWorktree {
                repo: Some(main.clone()),
                accepted: Some(accepted),
                origin: None,
                name,
                branch: Some(branch.clone()),
                use_existing_branch: false,
                start_from: None,
                // Run once the agent is on record.
                prepare_script: None,
                // Listed once the worktree is prepared.
                skip_list: true,
            },
            |dest, commit| {
                let ssh_path = hosts::host_path(&machine, dest).ok_or_else(|| {
                    format!("{machine} made it at {dest}, which Tempest cannot use")
                })?;
                let mut made_from = planned_made_from.clone();
                made_from.new_clone = is_new_clone.then(|| main.clone());
                let pending_wt = PendingWorktree {
                    path: ssh_path,
                    branch: branch.clone(),
                    branch_at: commit.map(str::to_owned),
                    host_repo: Some(main.clone()),
                    machine_target: Some(identity.0.clone()),
                    machine_id: Some(identity.1.clone()),
                    made_from,
                };
                if let Err(err) = progress.before_worktree(pending_wt) {
                    record_error = Some(err.clone());
                    return Err(err);
                }
                Ok(())
            },
        )
        .map_err(|error| {
            if let Some(err) = record_error {
                NotMade::CannotRecord(err)
            } else {
                NotMade::Failed(format!("{machine}: {error}"))
            }
        })?;
        let folder = started.created.path;
        let branch = started.created.commit.map(|at| BranchAt { name: started.created.branch, at });
        let path = hosts::host_path(&machine, &folder)
            .ok_or_else(|| format!("{machine} made it at {folder}, which Tempest cannot use"))?;
        // Asked for before the ticket is linked, so that its launch can be put on
        // record right after.
        let is_new_clone = cloned == Some(Cloned::New);
        let mut made_from = match &started.origin {
            Some(origin) => MadeFrom::remote(origin),
            // Without its commit, no agent is started there by a later run.
            None => MadeFrom {
                commit: host_worktrees::head_commit(&*runner, &folder).ok(),
                ..Default::default()
            },
        };
        made_from.new_clone = is_new_clone.then(|| started.repo.clone());
        // The ticket counts against the repository's limit once it is linked.
        // Whoever makes a worktree from an issue here holds the manager's
        // lock until theirs is, so none can come between the two.
        let linked = {
            let manager = self.manager.lock();
            match in_the_way(&manager.current_worktrees(&self.repo.id)) {
                Some(what) => Err(what),
                None => Ok(IssueLinkStore::update(&self.paths, |links| {
                    links.set(&path, detail.to_linked());
                })
                .map(|()| Instant::now())),
            }
        };
        let linked = match linked {
            Ok(linked) => linked,
            Err(what) => {
                let removed = host_worktrees::remove_worktree(
                    &*runner,
                    &started.repo,
                    &folder,
                    HostRemoval::Forced,
                    branch.as_ref(),
                );
                let left = match removed {
                    Ok(None) => None,
                    Ok(Some(error)) => Some(format!(
                        "The branch made for it on {machine} could not be deleted: {error}"
                    )),
                    Err(error) => Some(rollback_removal_failed_message(&path, &error)),
                };
                return Err(NotMade::InTheWay { what, left });
            }
        };
        reservation.attach(&path);
        self.own.borrow_mut().push(path.clone());

        let mut notes = Vec::new();
        if is_new_clone {
            let (clone, host_name) = (one_line(&started.repo), one_line(&machine));
            notes.push(format!("The repository was cloned to {clone} on {host_name}."));
        }
        notes.extend(started.created.warnings);
        if let Err(error) = &linked {
            let shown_path = one_line(&path);
            notes.push(format!("Could not remember the issue of {shown_path}: {error}"));
        }
        let repo = HostRepo {
            machine: machine.clone(),
            name: last_part(&started.repo),
            path: started.repo,
            local_repo: Some(self.repo.path.clone()),
            origin: started.origin.as_deref().map(RemoteId::of_clone),
            managed: is_new_clone,
        };
        Ok(HostTicketWorktree {
            path,
            kept: KeptOnHost {
                clone_remote: repo.origin.clone(),
                repo,
                on: identity,
                remote: started.origin,
                listed: started.listed,
            },
            folder,
            branch,
            made_from,
            linked_at: linked.ok(),
            notes,
        })
    }

    /// Whether the repository has a prepare script to run in a new worktree.
    pub fn has_prepare_script(&self) -> bool {
        !self.manager.lock().repo_settings(&self.repo.path).prepare_script.trim().is_empty()
    }

    /// Run the repository's prepare script, as it is now, in the worktree at
    /// `path`. Returns what the user is told: what went wrong with it, and that
    /// it was only run now where it was `left` by an earlier try, which may not
    /// have got to starting it. Sign-ins in addresses it printed are left out,
    /// as this is kept on disk.
    ///
    /// `Err` when it could not be run, or the line to the host was lost. That
    /// ends it there, as does the end of the Tempest that ran it: herdr-core
    /// ends a program once nobody waits for it. So one that was cut off is not
    /// still at work when it is run again.
    pub fn prepare(&self, path: &str, left: bool) -> Result<Option<String>, String> {
        let script = self.manager.lock().repo_settings(&self.repo.path).prepare_script;
        if script.trim().is_empty() {
            return Ok(None);
        }
        let (machine, folder) =
            hosts::parse_host_path(path).ok_or("its worktree is not on a host")?;
        let runner = self.runner(machine)?;
        let failed = host_worktrees::run_prepare_script(&*runner, &script, folder)?;
        let failed = failed.map(|said| host_worktrees::without_secrets(&said));
        let left = left.then(|| {
            "Tempest had not seen the prepare script finish, so it ran it before starting the agent."
                .to_owned()
        });
        let told: Vec<String> = left.into_iter().chain(failed).collect();
        Ok((!told.is_empty()).then(|| told.join(" ")))
    }

    /// List the working copies beside the worktree at `path` again, now that it
    /// is prepared: the script can have taken a while, or changed the branch.
    /// Returns what the user is told if the host could not.
    pub fn list_again(&self, path: &str, kept: &mut KeptOnHost) -> Option<String> {
        let prepared = Instant::now();
        let KeptOnHost { repo, listed, .. } = kept;
        let runner = self.runner(&repo.machine);
        match runner.and_then(|runner| host_worktrees::list_worktrees(&*runner, &repo.path)) {
            Ok(mut now) => {
                if let Some((_, folder)) = hosts::parse_host_path(path) {
                    now.is_known(folder);
                }
                *listed = now;
                None
            }
            Err(error) => {
                let (_, folder) = hosts::parse_host_path(path)?;
                *listed = HostListing::of_one_made(folder, listed.answered, prepared);
                Some(format!(
                    "The branch of {} is not shown for now, as {} could not list its worktrees: \
                     {error}",
                    shown_path(path),
                    one_line(&repo.machine)
                ))
            }
        }
    }

    /// Save a ticket's images in its worktree on a host. `attached_only` is as
    /// [`DownloadedImages::save`] has it.
    pub fn save_images(
        &self,
        path: &str,
        images: DownloadedImages,
        attached_only: Option<&str>,
    ) -> SavedImages {
        let client = match self.core() {
            Ok((client, _)) => client,
            Err(why) => return images.unsaved(&why),
        };
        let Some((machine, worktree)) = hosts::parse_host_path(path) else {
            return images.unsaved("its worktree is not on a host");
        };
        images.save_in(&HostImageFolder { client, machine, worktree }, attached_only)
    }

    /// Take back a worktree whose agent could not be started. Refused when
    /// the host cannot be asked, or an agent runs there after all: the word
    /// that it started can be lost with the line. Returns a notice if the
    /// worktree was removed but its branch could not be deleted (for instance,
    /// because a new commit arrived on it).
    pub fn discard(
        &self,
        made: &HostTicketWorktree,
        control: &Control,
    ) -> Result<Option<String>, String> {
        if control.has_live_agent_in_host_worktree(&made.path).map_err(|error| error.message)? {
            return Err("an agent is running there".to_owned());
        }
        let HostTicketWorktree { kept: KeptOnHost { repo, .. }, folder, branch, .. } = made;
        let runner = self.runner(&repo.machine)?;
        let branch_error = host_worktrees::remove_worktree(
            &*runner,
            &repo.path,
            folder,
            HostRemoval::Forced,
            branch.as_ref(),
        )?;
        placement::release_worktree(&self.paths, &made.path);
        self.own.borrow_mut().retain(|own| *own != made.path);
        let _ = IssueLinkStore::update_if_changed(&self.paths, |links| links.remove(&made.path));
        Ok(branch_error.map(|error| kept_branch_message(&repo.machine, branch.as_ref(), &error)))
    }

    /// Look for a worktree of the repository made on a host by an earlier run,
    /// in the clone `made_from` tells of. `Err` when that could not be told.
    /// Before an agent is started there, ask [`Self::not_to_start_in`] too.
    pub fn find(&self, path: &str, made_from: &MadeFrom) -> Result<Found, String> {
        let (mut repo, remote, on) = match self.find_clone(path, made_from)? {
            Found::Kept(clone) => clone,
            Found::Gone => return Ok(Found::Gone),
            Found::NotOurs(why) => return Ok(Found::NotOurs(why)),
        };
        let runner = self.runner_pinned(&repo.machine, &on)?;
        let mut listed = host_worktrees::list_worktrees(runner.as_ref(), &repo.path)?;
        // It was found to be this clone's just now.
        if let Some((_, folder)) = hosts::parse_host_path(path) {
            listed.is_known(folder);
        }
        // Asked of the clone itself, as when it was made: `remote` is what the
        // worktree has, which can be one of its own. Asked of every clone, as
        // one that was on record as Tempest's may be another by now.
        let clone = host_worktrees::probe_repo(runner.as_ref(), &repo.path)
            .map_err(|error| format!("{}: {error}", one_line(&repo.machine)))?;
        repo.managed = clone.as_ref().is_some_and(|clone| made_from.is_new_clone(clone));
        let clone_remote = match clone {
            Some(clone) => clone.origin,
            // Its worktrees are listed, so it is there, with `core.bare` on.
            // That does not make it another one.
            None => host_worktrees::remote_of_clone(runner.as_ref(), &repo.path)
                .map_err(|error| format!("{}: {error}", one_line(&repo.machine)))?,
        };
        let clone_remote = clone_remote.as_deref().map(RemoteId::of_clone);
        Ok(Found::Kept(KeptOnHost { repo, on, remote, clone_remote, listed }))
    }

    /// The clone of a worktree that [`Self::find`] looks for, and the address of
    /// its remote. Whether Tempest made it is left to `find`.
    fn find_clone(
        &self,
        path: &str,
        made_from: &MadeFrom,
    ) -> Result<Found<(HostRepo, Option<String>, Identity)>, String> {
        let Some((machine, folder)) = hosts::parse_host_path(path) else {
            return Ok(Found::NotOurs(format!("{} is not on a host", shown_path(path))));
        };
        let (host_name, folder_name) = (one_line(machine), shown_path(folder));
        let listed = self.core()?.0.machine_list().map_err(|error| error.to_string())?;
        let Some(known) = listed.named(machine).map_err(|error| error.to_string())? else {
            return Ok(Found::NotOurs(format!("there is no SSH host called {host_name} any more")));
        };
        if !known.is_connected() {
            return Err(format!("{host_name} is out of reach"));
        }
        if self.folders.borrow().is_another_machine(machine, &known.target, &known.id) {
            return Ok(Found::NotOurs(format!("{host_name} is now the name of another machine")));
        }
        let runner = self.runner(machine)?;
        let runner = runner.as_ref();
        let is_there = |folder: &str| is_there(runner, &host_name, folder);
        // A program cannot be started in a folder that is not there, which
        // would read as the host not answering.
        if !is_there(folder)? {
            return Ok(Found::Gone);
        }
        let mut there = host_worktrees::probe_repo(runner, folder)
            .map_err(|error| format!("{host_name}: {error}"))?
            .filter(|probe| probe.toplevel == folder);
        // The clone it was made in can be kept by a path that goes through a
        // link. It stays the one repository, not a second by git's path. The
        // host can keep more than one clone of it, and any of them can be the
        // one. While one cannot be told about and no other is the one, it is
        // asked about again later, not taken for leading elsewhere.
        if let Some(probe) = &mut there
            && self.folders.borrow().repo_at(machine, &probe.main).is_none()
        {
            let origin = self.manager.lock().origin_url(&self.repo.path);
            let leads_there = |known: &HostRepo| {
                Ok::<_, String>(
                    is_there(&known.path)?
                        && host_worktrees::leads_to(runner, &known.path, &probe.main)
                            .map_err(|error| format!("{host_name}: {error}"))?,
                )
            };
            let mut unsure = None;
            let mut found = None;
            let known_repos: Vec<HostRepo> = self
                .folders
                .borrow()
                .repos_for(machine, &self.repo.path, origin.as_deref())
                .into_iter()
                .cloned()
                .collect();
            for known in &known_repos {
                match leads_there(known) {
                    Ok(true) => {
                        found = Some(known.path.clone());
                        break;
                    }
                    Ok(false) => {}
                    Err(error) => {
                        unsure.get_or_insert(error);
                    }
                }
            }
            match (found, unsure) {
                (Some(path), _) => probe.main = path,
                (None, Some(error)) => return Err(error),
                (None, None) => {}
            }
        }
        let linked = there.as_ref().and_then(|probe| {
            self.folders
                .borrow()
                .repo_at(machine, &probe.main)
                .and_then(|kept| kept.local_repo.clone())
        });
        let ours = match (&there, &linked) {
            (None, _) => false,
            (Some(_), Some(local)) => *local == self.repo.path,
            (Some(probe), None) => match &probe.origin {
                Some(theirs) => {
                    self.is_known_remote(theirs, made_from, host_worktrees::same_remote)?
                }
                None => false,
            },
        };
        let is_linked = linked.is_some();
        let Some(probe) = there.filter(|_| ours) else {
            return Ok(Found::NotOurs(format!(
                "{folder_name} on {host_name} is no longer a worktree of this repository"
            )));
        };
        let repo = HostRepo {
            machine: machine.to_owned(),
            name: last_part(&probe.main),
            path: probe.main,
            local_repo: Some(self.repo.path.clone()),
            // A linked clone keeps the one on record: finding it does not say
            // that the clone is still the same (`probe_same_clone`).
            origin: probe.origin.as_deref().filter(|_| !is_linked).map(RemoteId::of_clone),
            managed: false,
        };
        Ok(Found::Kept((repo, probe.origin, identity_of(known))))
    }

    /// Why an agent that waits is not to be started in the worktree at `path`,
    /// going by what is there now, if so. `Err` when that could not be told.
    pub fn not_to_start_at(
        &self,
        path: &str,
        made_from: &MadeFrom,
    ) -> Result<Option<String>, String> {
        match self.find_clone(path, made_from)? {
            Found::Kept((clone, remote, _)) => {
                self.not_to_start_in(&clone, remote.as_deref(), made_from)
            }
            Found::Gone => Ok(Some(format!("{} is gone", one_line(path)))),
            Found::NotOurs(why) => Ok(Some(why)),
        }
    }

    /// Whether a clone's remote, `theirs`, is what it was when a worktree was
    /// made there, or is the `same` as the repository's. `Err` when the
    /// repository's could not be read.
    fn is_known_remote(
        &self,
        theirs: &str,
        made_from: &MadeFrom,
        same: fn(&str, &str) -> bool,
    ) -> Result<bool, String> {
        if made_from.remote.as_ref() == Some(&host_worktrees::remote_fingerprint(theirs)) {
            return Ok(true);
        }
        // The repository's address here can have changed since.
        let ours = self.manager.lock().read_origin_url(&self.repo.path).map_err(|error| {
            format!("the remote of {} could not be read: {error}", one_line(&self.repo.name))
        })?;
        Ok(ours.is_some_and(|ours| same(&ours, theirs)))
    }

    /// Why an agent that was to work in a worktree in `clone`, whose remote is
    /// at `remote`, is not to be started there, if so. The sidebar's link says
    /// which repository a clone is shown under, and goes by its path: another
    /// project can have been put there since. `Err` when that could not be told.
    pub fn not_to_start_in(
        &self,
        clone: &HostRepo,
        remote: Option<&str>,
        made_from: &MadeFrom,
    ) -> Result<Option<String>, String> {
        let (path, machine) = (one_line(&clone.path), one_line(&clone.machine));
        if remote.is_none() && made_from.remote.is_none() {
            let is_the_one = match &made_from.commit {
                Some(commit) => host_worktrees::has_commit(
                    self.runner(&clone.machine)?.as_ref(),
                    &clone.path,
                    commit,
                )
                .map_err(|error| format!("{machine}: {error}"))?,
                None => false,
            };
            return Ok((!is_the_one).then(|| {
                format!(
                    "{path} on {machine} has no remote it can be known by, and nothing else shows \
                     that its worktree was made there"
                )
            }));
        }
        let is_known = match remote {
            Some(theirs) => self.is_known_remote(theirs, made_from, same_endpoint)?,
            None => false,
        };
        Ok((!is_known).then(|| {
            format!(
                "the remote of {path} on {machine} is not what it was when its worktree was made"
            )
        }))
    }

    /// Whether `place` has asked `machine` what it runs or whether it has the
    /// agent in this poll.
    #[cfg(test)]
    pub fn touched_host(&self, machine: &str) -> bool {
        self.systems.borrow().contains_key(machine) || self.has_agent.borrow().contains_key(machine)
    }
}

/// Runs programs on `machine` only while herdr-core still maps `machine` to
/// `expected` (`target`, `id`).
struct PinnedRunner {
    inner: Box<dyn HostRunner>,
    client: HcClient,
    machine: String,
    expected: Identity,
}

impl HostRunner for PinnedRunner {
    fn run(
        &self,
        argv: &[&str],
        cwd: Option<&str>,
        within: std::time::Duration,
    ) -> Result<tempest_core::host_worktrees::RunOutput, String> {
        if self.expected.0.trim().is_empty() || self.expected.1.is_empty() {
            return Err(format!(
                "herdr-core did not say which machine {} is, so nothing was sent to it.",
                self.machine
            ));
        }
        let listed = self
            .client
            .machine_list()
            .map_err(|error| host_worktrees::without_secrets(&error.to_string()))?;
        let known = listed
            .named(&self.machine)
            .map_err(|error| host_worktrees::without_secrets(&error.to_string()))?;
        match known {
            Some(known) if identity_of(known) == self.expected => self.inner.run(argv, cwd, within),
            Some(_) => Err(format!(
                "{} is now the name of another machine, so nothing was sent to it.",
                self.machine
            )),
            None => Err(format!("{} is no longer one of the hosts.", self.machine)),
        }
    }
}

/// The address `machine` can be told to clone a repository from, `origin`, or
/// why it is not to be.
fn check_may_clone<'a>(machine: &str, origin: Option<&'a str>) -> Result<&'a str, String> {
    let origin = origin.ok_or("this repository has no remote for a host to clone it from")?;
    if host_worktrees::may_hold_token(origin) {
        let host_name = one_line(machine);
        return Err(format!(
            "{host_name} has no clone of this repository, and its remote's address, {}, looks \
             like it has a token in it. Make one worktree on {host_name} with New Worktree, \
             which asks before it sends the address",
            host_worktrees::shown_address(origin)
        ));
    }
    Ok(origin)
}

/// `clone`, on record on a machine, unless Tempest made it and the user has
/// deleted it there: none means that it can be cloned again. Another clone on
/// record is not used in its place, as it can be another repository's, or be
/// gone too.
pub(super) fn usable_clone<'a>(
    runner: &dyn HostRunner,
    clone: &'a HostRepo,
) -> Result<Option<&'a HostRepo>, String> {
    let is_usable = !clone.managed || is_there(runner, &one_line(&clone.machine), &clone.path)?;
    Ok(is_usable.then_some(clone))
}

/// Where `machine` would clone the repository at `origin`, asked before it does.
/// `Err` when a worktree of a clone that was there still is, among those listed
/// or `more`: a new clone's git would not know of it, and Tempest would let go
/// of it with what is open there.
pub(super) fn place_to_clone(
    runner: &dyn HostRunner,
    folders: &HostFolders,
    machine: &str,
    origin: &str,
    more: &[String],
) -> Result<String, String> {
    place_to_clone_info(runner, folders, machine, origin, more).map(|place| place.path)
}

fn place_to_clone_info(
    runner: &dyn HostRunner,
    folders: &HostFolders,
    machine: &str,
    origin: &str,
    more: &[String],
) -> Result<host_worktrees::ClonePlace, String> {
    let listed = folders.of(machine).map(|folder| folder.path.as_str());
    let more = more.iter().filter_map(|path| hosts::parse_host_path(path));
    let more = more.filter(|(on, _)| *on == machine).map(|(_, path)| path);
    let worktrees: Vec<&str> = listed.chain(more).collect();
    let place = host_worktrees::clone_place(runner, origin, &worktrees)?;
    match place.orphan {
        None => Ok(place),
        Some(worktree) => Err(format!(
            "the clone at {} on {} is gone, but its worktree at {} is still there. Put the clone \
             back, or delete that folder once nothing in it is needed, and the repository is \
             cloned there again",
            shown_path(&place.path),
            one_line(machine),
            shown_path(&worktree)
        )),
    }
}

/// Adopt a host clone left by an interrupted claim if it exists, matches the
/// recorded machine and remote, and is not already in `folders`.
/// Returns `Err` when the host is temporarily unreachable so recovery retries.
pub(super) fn adopt_pending_clone_with(
    client: &HcClient,
    runner_on: &RunnerOn,
    folders: &HostFolders,
    clone: &PendingHostClone,
    local_repo: Option<&str>,
) -> Result<Option<(MadeClone, Option<HostListing>)>, String> {
    if folders.repo_at(&clone.machine, &clone.path).is_some() {
        return Ok(None);
    }
    let listed = client.machine_list().map_err(|error| error.to_string())?;
    let Some(known) = listed.named(&clone.machine).map_err(|error| error.to_string())? else {
        return Ok(None);
    };
    let expected_identity = (clone.machine_target.clone(), clone.machine_id.clone());
    if identity_of(known) != expected_identity {
        return Ok(None);
    }
    let host_name = one_line(&clone.machine);
    if !known.is_connected() {
        return Err(format!("{host_name} is out of reach"));
    }
    let runner = runner_on(&clone.machine);
    if !is_there(runner.as_ref(), &host_name, &clone.path)? {
        return Ok(None);
    }
    let Some(probe) = host_worktrees::probe_repo(runner.as_ref(), &clone.path)
        .map_err(|error| format!("{host_name}: {error}"))?
    else {
        return Ok(None);
    };
    let is_main = host_worktrees::leads_to(runner.as_ref(), &clone.path, &probe.main)
        .map_err(|error| format!("{host_name}: {error}"))?;
    let same_origin = probe
        .origin
        .as_deref()
        .is_some_and(|url| host_worktrees::remote_fingerprint(url) == clone.remote_fingerprint);
    if !is_main || !same_origin {
        return Ok(None);
    }
    let listed_wts = host_worktrees::list_worktrees(runner.as_ref(), &probe.main).ok();
    let repo = HostRepo {
        machine: clone.machine.clone(),
        name: last_part(&probe.main),
        path: probe.main,
        local_repo: local_repo.map(str::to_owned),
        origin: Some(clone.origin.clone()),
        managed: clone.managed,
    };
    Ok(Some((MadeClone { repo, on: expected_identity }, listed_wts)))
}

/// Clean up an unrecorded worktree left on a host by an interrupted claim.
/// Verifies machine identity, clone identity, and that no live agent is running
/// there before removing it. Returns `Err` when the host is temporarily
/// unreachable or removal failed so recovery retries.
pub(super) fn discard_pending_worktree_with(
    client: &HcClient,
    runner_on: &RunnerOn,
    paths: &Paths,
    wt: &PendingWorktree,
    local_origin: Option<&str>,
    control: Option<&Control>,
) -> Result<PendingWorktreeOutcome, String> {
    let Some((machine, folder)) = hosts::parse_host_path(&wt.path) else {
        return Ok(PendingWorktreeOutcome::Cleared { kept_branch: None });
    };
    let listed = client.machine_list().map_err(|error| error.to_string())?;
    let Some(known) = listed.named(machine).map_err(|error| error.to_string())? else {
        placement::release_worktree(paths, &wt.path);
        return Ok(PendingWorktreeOutcome::Cleared { kept_branch: None });
    };
    if wt.machine_target.as_deref() != Some(known.target.as_str())
        || wt.machine_id.as_deref() != Some(known.id.as_str())
    {
        placement::release_worktree(paths, &wt.path);
        return Ok(PendingWorktreeOutcome::Cleared { kept_branch: None });
    }
    let host_name = one_line(machine);
    if !known.is_connected() {
        return Err(format!("{host_name} is out of reach"));
    }
    if let Some(control) = control
        && control.has_live_agent_in_host_worktree(&wt.path).map_err(|err| err.message)?
    {
        return Ok(PendingWorktreeOutcome::AgentRunning);
    }
    let runner = runner_on(machine);
    if !is_there(runner.as_ref(), &host_name, folder)? {
        placement::release_worktree(paths, &wt.path);
        return Ok(PendingWorktreeOutcome::Cleared { kept_branch: None });
    }
    let Some(probe) = host_worktrees::probe_repo(runner.as_ref(), folder)
        .map_err(|error| format!("{host_name}: {error}"))?
    else {
        placement::release_worktree(paths, &wt.path);
        return Ok(PendingWorktreeOutcome::Cleared { kept_branch: None });
    };
    if probe.toplevel != folder || probe.main == folder {
        return Ok(PendingWorktreeOutcome::Cleared { kept_branch: None });
    }
    if let Some(expected_repo) = wt.host_repo.as_deref() {
        let same_clone = host_worktrees::leads_to(runner.as_ref(), expected_repo, &probe.main)
            .map_err(|error| format!("{host_name}: {error}"))?;
        if !same_clone {
            return Ok(PendingWorktreeOutcome::Cleared { kept_branch: None });
        }
    }
    let matches_clone = match (&probe.origin, &wt.made_from.remote) {
        (Some(theirs), Some(expected_fp)) => {
            host_worktrees::remote_fingerprint(theirs) == *expected_fp
                || local_origin.is_some_and(|ours| same_endpoint(ours, theirs))
        }
        (Some(theirs), None) => local_origin.is_some_and(|ours| same_endpoint(ours, theirs)),
        (None, None) => match &wt.made_from.commit {
            Some(commit) => host_worktrees::has_commit(runner.as_ref(), &probe.main, commit)
                .map_err(|error| format!("{host_name}: {error}"))?,
            None => false,
        },
        (None, Some(_)) => false,
    };
    if !matches_clone {
        return Ok(PendingWorktreeOutcome::Cleared { kept_branch: None });
    }
    // Verify the worktree is still on the exact branch pickup created: a
    // replacement worktree on another branch must never be forcibly removed.
    let on_branch = host_worktrees::current_branch(runner.as_ref(), folder)
        .map_err(|error| format!("{host_name}: {error}"))?;
    if on_branch.as_deref() != Some(wt.branch.as_str()) {
        return Ok(PendingWorktreeOutcome::Cleared { kept_branch: None });
    }
    let branch =
        wt.branch_at.as_ref().map(|at| BranchAt { name: wt.branch.clone(), at: at.clone() });
    let branch_error = host_worktrees::remove_worktree(
        runner.as_ref(),
        &probe.main,
        folder,
        HostRemoval::Forced,
        branch.as_ref(),
    )?;
    placement::release_worktree(paths, &wt.path);
    let kept_branch = match branch_error {
        Some(error) => Some(kept_branch_message(machine, branch.as_ref(), &error)),
        None if branch.is_none() => Some(unrecorded_branch_kept_message(machine, &wt.branch)),
        None => None,
    };
    Ok(PendingWorktreeOutcome::Cleared { kept_branch })
}

/// Notice when an interrupted claim had no recorded starting commit, so
/// recovery removed the worktree but kept its branch to avoid losing commits.
fn unrecorded_branch_kept_message(machine: &str, branch: &str) -> String {
    format!(
        "Kept branch {} on {}: its starting commit was not recorded",
        host_worktrees::shown_host_path(branch),
        host_worktrees::shown_host_path(machine),
    )
}

/// Notice shown when rolling back a newly created host worktree fails.
fn rollback_removal_failed_message(path: &str, error: &str) -> String {
    let shown = host_worktrees::shown_host_path(path);
    format!("The worktree made for it at {shown} could not be removed: {error}")
}

/// Notice when a host ticket worktree was removed but deleting its branch
/// reported an error (for instance, because a new commit arrived on it).
/// Preserves line breaks in `error` so callers can apply folded tracker-key
/// redaction before flattening onto one line.
fn kept_branch_message(machine: &str, branch: Option<&BranchAt>, error: &str) -> String {
    let host_name = host_worktrees::shown_host_path(machine);
    let error = host_worktrees::without_secrets_in_output(error);
    match branch {
        Some(branch) => format!(
            "Problem deleting branch {} on {host_name}: {error}",
            host_worktrees::shown_host_path(&branch.name),
        ),
        None => format!("Problem deleting the branch made for it on {host_name}: {error}"),
    }
}

/// Whether `folder` is there on the machine called `host_name`.
fn is_there(runner: &dyn HostRunner, host_name: &str, folder: &str) -> Result<bool, String> {
    host_worktrees::is_there(runner, folder)?
        .ok_or_else(|| format!("{host_name} could not say whether {} is there", shown_path(folder)))
}

fn last_part(path: &str) -> String {
    path.rsplit('/').find(|part| !part.is_empty()).unwrap_or("/").to_owned()
}

/// What went wrong on each host, or with each ticket, one after another.
/// Further lines of an error are indented: what a program said there could pass
/// for another's.
pub(super) fn listed_errors(errors: &[String]) -> String {
    let errors: Vec<String> = errors.iter().map(|error| error.replace('\n', "\n    ")).collect();
    errors.join("\n")
}

/// `box is`, or `box and vps are`.
fn is_or_are(machines: &[String]) -> String {
    match machines {
        [one] => format!("{one} is"),
        _ => format!("{} are", machines.join(" and ")),
    }
}

/// That `machines` did not say what they run.
fn no_system_said(machines: &[String]) -> String {
    let shown: Vec<String> = machines.iter().map(|machine| shown_path(machine)).collect();
    match &shown[..] {
        [one] => format!("{one} did not say which operating system it runs"),
        _ => format!("{} did not say which operating systems they run", shown.join(" and ")),
    }
}

/// What is on record of a clone on a host whose remote is at `url`.
#[cfg(test)]
pub(super) fn on_record(url: &str) -> Option<RemoteId> {
    Some(RemoteId::of_clone(url))
}

/// Hosts on which one program gives one answer, and no other is run.
#[cfg(test)]
pub(super) fn hosts_that_say(program: &'static str, code: i32, stdout: &'static str) -> RunnerOn {
    use tempest_core::host_worktrees::RunOutput;

    struct Says(&'static str, i32, &'static str);

    impl HostRunner for Says {
        fn run(
            &self,
            argv: &[&str],
            _cwd: Option<&str>,
            _within: std::time::Duration,
        ) -> Result<RunOutput, String> {
            assert_eq!(argv[0], self.0);
            Ok(RunOutput { code: Some(self.1), stdout: self.2.to_owned(), ..Default::default() })
        }
    }

    Box::new(move |_| Box::new(Says(program, code, stdout)))
}

/// A folder on a host, a path to one, or a host's name, to be shown in a
/// message: on one line, and with what of an address in it can be a secret left
/// out ([`host_worktrees::without_secrets_in_path`]). A name can be anything.
/// Hidden before and after it is put on one line, as that can make or undo
/// what an address is told by. An escape sequence can do both at once, as it
/// takes the text in it along, an `@` too: then nothing of the address is shown.
fn shown_path(path: &str) -> String {
    use host_worktrees::without_secrets_in_path as hidden;

    let shown = hidden(&one_line(&hidden(path)));
    let starts_sequence = |c: char| c == '\x1b' || ('\u{80}'..='\u{9f}').contains(&c);
    match host_worktrees::first_address_prefix_end(&shown) {
        Some(end) if path.contains(starts_sequence) => format!("{}…", &shown[..end]),
        _ => shown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_named_in_a_message_has_no_secret_of_an_address_in_it() {
        let shown = |path: &str| {
            let shown = shown_path(path);
            for secret in ["alice", "s3cret", "t0k3n"] {
                assert!(!shown.contains(secret), "{path:?} shown as {shown:?}");
            }
            shown
        };
        assert_eq!(shown("/srv/app"), "/srv/app");
        assert_eq!(
            shown("ssh://box/srv/a1b2c3d4e5f6a7b8c9d0/app"),
            "ssh://box/srv/a1b2c3d4e5f6a7b8c9d0/app"
        );
        assert_eq!(shown("C:/Users/me/app"), "C:/Users/me/app");
        shown("/srv/https://alice:s3cret@example.test/app");
        shown("/srv/https://example.test/app?token=t0k3n");
        shown("ssh://box/srv/https://alice:s3cret@example.test/app\nmore");
        // An address inside an `ssh://` path (including an invalid empty host).
        shown("ssh:///srv/https://example.test/app?token=t0k3n");
        shown("ssh:///srv/https://alice:s3cret@example.test/app?token=t0k3n");
        shown("ssh:///srv/https:/alice:s3cret@example.test/app?token=t0k3n");
        shown("ssh:///srv/https:/example.test/app?token=t0k3n");
        // Single-slash addresses (as POSIX path normalisation leaves them).
        shown("/srv/https:/alice:s3cret@example.test/app");
        shown("/srv/https:/example.test/app?token=t0k3n");
        shown("/srv/https:/example.test/team's/repo?token=t0k3n");
        // Apostrophes, spaces, quotes and line breaks in folder names.
        shown("/srv/https://example.test/team's/repo?token=t0k3n");
        shown("/srv/https://example.test/app?owner=O'Brien&token=t0k3n");
        shown("/srv/https://example.test/my team/repo?token=t0k3n");
        shown("/srv/https://example.test/my \"team\"/repo?token=t0k3n");
        shown("/srv/https://example.test/app\n?token=t0k3n");
        // Putting it on one line neither makes nor undoes an address.
        shown("/srv/https:/\x1b[0m/alice:s3cret@example.test/app");
        shown("/srv/https://alice:s3cret\x1b[@example.test/app");
        shown("/srv/https:/alice:s3cret\x1b[@example.test/app");
        shown("/srv/http\x1b[0ms:/alice:s3cret\x1b[@example.test/app");
        shown("/srv/https:\x1b[0m/alice:s3cret\x1b[@example.test/app");
        // Nor does having its slashes or delimiters escaped, as in JSON.
        shown(r"/srv/https:\/\/alice:s3cret@example.test\/app");
        shown(r"/srv/https:\/alice:s3cret@example.test\/app");
        shown(r"https:\/\/alice:s3cret\u0040example.test/app");
        shown(r"/srv/https:\u002f\u002falice:s3cret\u0040example.test\u002fapp");
        shown(r"/srv/https\u003a\u002f\u002falice:s3cret\u0040example.test\u002fapp");
        shown(r"/srv/https:\u002fexample.test/app\u003ftoken=t0k3n");
        shown(r"href=\u0022https\u003a\u002falice:s3cret\u0040example.test/app\u0022");
        shown("/srv/https:\\\x1b[0m/\\/alice:s3cret@example.test/app");
        shown("/srv/https:\\\x1b[0m/alice:s3cret\x1b[@example.test/app");
        shown("/srv/https\\u003a\x1b[0m\\u002f\\u002falice:s3cret\x1b]0;@\x07example.test/app");
        shown("/srv/https://alice:s3cret\\u00\x1b[0m40example.test/app");
        assert_eq!(shown(r"C:\srv\app"), r"C:\srv\app");
        // Nor do both at once.
        shown("/srv/https:/\x1b[0m/alice:s3cret\x1b[@example.test/app");
        shown("/srv/https:\\\x1b[0m/\\/alice:s3cret\x1b[@example.test/app");
        shown("/srv/https:/\u{9b}0m/alice:s3cret\x1b]0;@\x07example.test/app");
        shown("/srv/https:/\x1b[0m/example.test/app\x1b[?token=t0k3n");
        assert_eq!(shown("/srv/\x1b[1mapp"), "/srv/app");
        assert_eq!(shown("C:/\x1b[1mapp"), "C:/app");
        assert!(!shown("/srv/a\nb").contains('\n'));
    }

    #[test]
    fn a_host_that_did_not_say_what_it_runs_is_named_without_a_secret() {
        let said = |machines: &[&str]| {
            no_system_said(&machines.iter().map(|name| (*name).to_owned()).collect::<Vec<_>>())
        };
        assert_eq!(said(&["me@box"]), "me@box did not say which operating system it runs");
        let two = said(&["box", "https://alice:s3cret@example.test/app\nmore"]);
        assert!(two.starts_with("box and "), "{two}");
        assert!(two.ends_with(" did not say which operating systems they run"), "{two}");
        let escaped = said(&[r"https:\/\/alice:s3cret@example.test"]);
        let unicode_escaped = said(&[r"https:\/\/alice:s3cret\u0040example.test"]);
        for hidden in ["alice", "s3cret", "\n"] {
            assert!(
                !two.contains(hidden)
                    && !escaped.contains(hidden)
                    && !unicode_escaped.contains(hidden),
                "{two} {escaped} {unicode_escaped}"
            );
        }
    }

    #[test]
    fn a_clone_is_the_one_tempest_made_only_where_and_as_it_was_made() {
        let (path, remote) = ("/home/me/tempest/repos/app", "git@example.test:team/app.git");
        let made = MadeFrom { new_clone: Some(path.to_owned()), ..MadeFrom::remote(remote) };
        let clone = |path: &str, remote: Option<&str>| RepoProbe {
            main: path.to_owned(),
            toplevel: path.to_owned(),
            origin: remote.map(str::to_owned),
        };
        assert!(made.is_new_clone(&clone(path, Some(remote))));
        let moved = clone("/home/me/src/app", Some(remote));
        assert!(!made.is_new_clone(&moved), "moved, or another");
        assert!(!made.is_new_clone(&clone(path, Some("git@example.test:team/another.git"))));
        assert!(!made.is_new_clone(&clone(path, None)));
        // One that was there before the ticket, or a record of an older version.
        assert!(!MadeFrom::remote(remote).is_new_clone(&clone(path, Some(remote))));
        assert!(!MadeFrom::default().is_new_clone(&clone(path, None)));
    }

    #[test]
    fn a_link_is_forgotten_only_while_it_is_for_the_same_issue() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().join("config"));
        let issue = |number: u64| LinkedIssue {
            source: tempest_core::issue::IssueSource::Linear,
            number,
            title: "Task".into(),
            url: format!("https://linear.app/x/issue/TEM-{number}"),
            repo_slug: None,
            identifier: Some(format!("TEM-{number}")),
        };
        IssueLinkStore::update(&paths, |links| {
            links.set("ssh://box/gone", issue(1));
            // Another was made where the second was.
            links.set("ssh://box/again", issue(3));
        })
        .unwrap();
        let gone = ["gone", "again"].map(|name| (format!("ssh://box/{name}"), issue(1)));
        assert_eq!(forget_links(&paths, &gone), ["ssh://box/gone"]);
        let left = IssueLinkStore::load(&paths);
        assert_eq!(left.get("ssh://box/gone"), None);
        assert_eq!(left.get("ssh://box/again"), Some(&issue(3)));
    }

    #[test]
    fn kept_branch_message_names_branch_host_and_redacts_secrets() {
        let branch = BranchAt { name: "me/tem-237".into(), at: "1".repeat(40) };
        let moved =
            kept_branch_message("box", Some(&branch), tempest_core::vcs::BRANCH_MOVED_ERROR);
        assert_eq!(
            moved,
            format!(
                "Problem deleting branch me/tem-237 on box: {}",
                tempest_core::vcs::BRANCH_MOVED_ERROR
            )
        );

        let dirty = kept_branch_message(
            "https://alice:s3cret@example.test\nbox",
            Some(&BranchAt {
                name: "https://alice:s3cret@example.test/branch".into(),
                at: "1".repeat(40),
            }),
            "line 1 https://alice:s3cret@example.test/repo\nline 2",
        );
        for hidden in ["alice", "s3cret"] {
            assert!(!dirty.contains(hidden), "{dirty:?}");
        }
        // Diagnostic line breaks stay intact so callers can run folded
        // tracker-key redaction before flattening onto one line.
        assert!(dirty.contains("\nline 2"), "{dirty:?}");

        // Non-address credentials in branch names (bare tokens and KEY=VALUE).
        let token = "ghp_1234567890abcdef1234567890abcdef1234";
        let with_token = kept_branch_message(
            "box",
            Some(&BranchAt { name: format!("me/{token}"), at: "1".repeat(40) }),
            tempest_core::vcs::BRANCH_MOVED_ERROR,
        );
        assert!(!with_token.contains(token), "{with_token:?}");

        let with_kv = kept_branch_message(
            "box",
            Some(&BranchAt { name: "me/PASSWORD=orchid".into(), at: "1".repeat(40) }),
            tempest_core::vcs::BRANCH_MOVED_ERROR,
        );
        assert!(!with_kv.contains("orchid"), "{with_kv:?}");

        // Unrestored deletion diagnostics and raw git stderr starting with
        // "it was deleted" are both surfaced verbatim without contradicting or
        // claiming local deletion.
        let deleted = kept_branch_message(
            "box",
            Some(&branch),
            "it was deleted, could not be verified afterwards, and could not be restored (previous commit: abc)",
        );
        assert_eq!(
            deleted,
            "Problem deleting branch me/tem-237 on box: it was deleted, could not be verified afterwards, and could not be restored (previous commit: abc)"
        );
        let refused = kept_branch_message(
            "box",
            Some(&branch),
            "it was deleted in the mirror; local deletion refused",
        );
        assert_eq!(
            refused,
            "Problem deleting branch me/tem-237 on box: it was deleted in the mirror; local deletion refused"
        );

        let unnamed = kept_branch_message("box", None, tempest_core::vcs::BRANCH_MOVED_ERROR);
        assert_eq!(
            unnamed,
            format!(
                "Problem deleting the branch made for it on box: {}",
                tempest_core::vcs::BRANCH_MOVED_ERROR
            )
        );

        assert_eq!(
            unrecorded_branch_kept_message("box", "me/tem-237"),
            "Kept branch me/tem-237 on box: its starting commit was not recorded"
        );
        let unrecorded_secret = unrecorded_branch_kept_message(
            "https://alice:s3cret@example.test",
            "me/PASSWORD=orchid",
        );
        for hidden in ["alice", "s3cret", "orchid"] {
            assert!(!unrecorded_secret.contains(hidden), "{unrecorded_secret:?}");
        }

        let rollback_err = rollback_removal_failed_message(
            &format!("ssh://box/srv/worktrees/{token}"),
            "permission denied",
        );
        assert!(!rollback_err.contains(token), "{rollback_err:?}");
        assert_eq!(
            rollback_err,
            "The worktree made for it at ssh://box/srv/worktrees/… could not be removed: permission denied"
        );
    }
}
