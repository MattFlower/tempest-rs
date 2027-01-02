//! Measuring machines for placement, against herdr-core.
//!
//! [`tempest_core::placement`] decides; this module finds out what it
//! decides on: this Mac's load, each host's (asked over herdr-core), and
//! how many of Tempest's agents are open and working on each. The app's
//! New Worktree dialog, `create_worktree` and fan-out runs all measure
//! here, so they agree on what busy means.

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use crate::types::AgentKind;
use tempest_core::config::{AutomaticHosts, Paths};
use tempest_core::host_worktrees::{HostRunner, QUICK, RunOutput};
use tempest_core::hosts::HostFolders;
use tempest_core::placement::{
    self, Candidate, MachineLoad, Placed, Placement, PlacementConfig, Snapshot, Want,
};
use tempest_hc::{HcClient, HcError, HcTerminal, MachineList, labels};

/// What an [`HcRunner`] is given to.
pub use tempest_core::{host_worktrees, hosts};

/// Runs programs on a machine through herdr-core.
pub struct HcRunner {
    pub client: HcClient,
    pub machine: String,
}

impl HcRunner {
    fn run_inner(
        &self,
        argv: &[&str],
        cwd: Option<&str>,
        within: Duration,
    ) -> Result<RunOutput, (String, tempest_core::redact::CollectedSecrets)> {
        let out = self
            .client
            .exec_argv(Some(&self.machine), argv, cwd, &BTreeMap::new(), None, within)
            // It can name the folder, whose path can have an address in it.
            .map_err(|error| {
                host_worktrees::without_secrets_in_output_collecting(&format!(
                    "{}: {error}",
                    self.machine
                ))
            })?;
        let stdout_lossy = std::str::from_utf8(&out.stdout).is_err();
        Ok(RunOutput {
            code: if out.timed_out { None } else { out.code },
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            truncated: out.truncated,
            stdout_lossy,
        })
    }
}

impl HostRunner for HcRunner {
    fn run(&self, argv: &[&str], cwd: Option<&str>, within: Duration) -> Result<RunOutput, String> {
        self.run_inner(argv, cwd, within).map_err(|(error, _)| error)
    }

    fn run_collecting(
        &self,
        argv: &[&str],
        cwd: Option<&str>,
        within: Duration,
    ) -> Result<RunOutput, (String, tempest_core::redact::CollectedSecrets)> {
        self.run_inner(argv, cwd, within)
    }
}

/// Agents counted on one machine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AgentCounts {
    pub working: u32,
    pub live: u32,
}

/// Count Tempest's agents on each machine (`None`: this Mac) and the
/// worktrees that have one open. An agent that has not yet said what it
/// is doing counts as working: it was most likely just given a prompt.
pub fn count_agents(
    terminals: &[HcTerminal],
) -> (BTreeMap<Option<String>, AgentCounts>, HashSet<String>) {
    let mut counts: BTreeMap<Option<String>, AgentCounts> = BTreeMap::new();
    let mut occupied = HashSet::new();
    for terminal in terminals.iter().filter(|terminal| terminal.is_live()) {
        let Some(kind) = terminal.labels.get(labels::KIND) else {
            continue;
        };
        if AgentKind::parse(kind).is_none() {
            continue;
        }
        let worktree = terminal.labels.get(labels::WORKTREE).cloned().unwrap_or_default();
        let machine = hosts::parse_host_path(&worktree).map(|(machine, _)| machine.to_owned());
        let count = counts.entry(machine).or_default();
        count.live += 1;
        if matches!(terminal.reported_state(), None | Some("working")) {
            count.working += 1;
        }
        if !worktree.is_empty() {
            occupied.insert(worktree);
        }
    }
    (counts, occupied)
}

/// Ask a host how loaded it is.
pub fn host_load(client: &HcClient, machine: &str) -> Option<MachineLoad> {
    let out = client.exec(Some(machine), placement::LOAD_SCRIPT, None, QUICK).ok()?;
    if !out.succeeded() {
        return None;
    }
    placement::parse_load(&out.text())
}

/// The hosts that could take a new worktree: connected, set to take work,
/// allowed for the repository, and accepted by `eligible`, which is asked last
/// (it may have to ask the host). `Err` if herdr-core did not list them.
pub fn candidate_hosts(
    client: &HcClient,
    host_folders: &HostFolders,
    allowed: &AutomaticHosts,
    eligible: &dyn Fn(&str) -> bool,
) -> Result<Vec<String>, HcError> {
    Ok(candidates_in(&client.machine_list()?, host_folders, allowed, eligible).0)
}

/// The [`candidate_hosts`] among those `listed`, and whether there might be
/// more: one that this version cannot read, or of which it is not known whether
/// it is connected. `eligible` is not asked of the latter: that can mean asking
/// the host, which may be out of reach and is not chosen anyway.
pub fn candidates_in(
    listed: &MachineList,
    host_folders: &HostFolders,
    allowed: &AutomaticHosts,
    eligible: &dyn Fn(&str) -> bool,
) -> (Vec<String>, bool) {
    let may_take = |machine: &str| host_folders.takes_work(machine) && allowed.allows(machine);
    let could_be = |machine: &str| may_take(machine) && eligible(machine);
    let connected = listed.machines.iter().filter(|machine| {
        machine.is_connected()
            && !host_folders.is_another_machine(&machine.name, &machine.target, &machine.id)
    });
    let found = connected.map(|machine| machine.name.clone()).filter(|name| could_be(name));
    let mut unsure = listed.machines.iter().filter(|machine| machine.connection().is_none());
    let more = listed.unread.iter().any(|name| name.as_deref().is_none_or(could_be))
        || unsure.any(|machine| may_take(&machine.name));
    (found.collect(), more)
}

/// Measure this Mac and `hosts` (asked all at once) for a placement.
/// Blocks for as long as the slowest host takes to answer, up to
/// [`QUICK`]: keep it off the main thread.
pub fn snapshot(
    client: &HcClient,
    config: &PlacementConfig,
    host_folders: &HostFolders,
    hosts: &[String],
) -> Snapshot {
    let terminals = our_terminals(client).unwrap_or_default();
    snapshot_with(&terminals, client, config, host_folders, hosts)
}

/// Tempest's terminals, whose agents a [`snapshot`] counts.
fn our_terminals(client: &HcClient) -> Result<Vec<HcTerminal>, HcError> {
    client.list(&BTreeMap::from([(labels::OWNER.to_owned(), "1".to_owned())]))
}

/// A [`snapshot`] in which the agents in `terminals` count.
fn snapshot_with(
    terminals: &[HcTerminal],
    client: &HcClient,
    config: &PlacementConfig,
    host_folders: &HostFolders,
    hosts: &[String],
) -> Snapshot {
    let (counts, occupied) = count_agents(terminals);
    let with_counts = |load: MachineLoad, machine: Option<&str>| {
        let count = counts.get(&machine.map(str::to_owned)).copied().unwrap_or_default();
        MachineLoad { working_agents: count.working, live_agents: count.live, ..load }
    };
    let loads: Vec<Option<MachineLoad>> = std::thread::scope(|scope| {
        let asked: Vec<_> = hosts
            .iter()
            .map(|machine| {
                let client = client.clone();
                scope.spawn(move || host_load(&client, machine))
            })
            .collect();
        asked.into_iter().map(|handle| handle.join().ok().flatten()).collect()
    });
    Snapshot {
        local: placement::local_load().map(|load| with_counts(load, None)),
        local_limits: Some(config.limits()),
        hosts: hosts
            .iter()
            .zip(loads)
            .map(|(machine, load)| Candidate {
                machine: machine.clone(),
                load: load.map(|load| with_counts(load, Some(machine))),
                limits: config.with_overrides(host_folders.placement(machine)).limits(),
            })
            .collect(),
        occupied,
    }
}

/// Decide where a new worktree goes and reserve its room, measuring the
/// hosts only when this Mac turns out to be busy. `allowed` is what the
/// repository's settings say of the hosts, which a host asked for by name
/// does not go by; `eligible` says which hosts could make this worktree at
/// all (they keep a clone of its repository). Blocks: keep it off the main
/// thread.
pub fn place_new_worktree(
    client: &HcClient,
    paths: &Paths,
    config: &PlacementConfig,
    host_folders: &HostFolders,
    allowed: &AutomaticHosts,
    want: &Want,
    eligible: &dyn Fn(&str) -> bool,
) -> Placed {
    if *want != Want::Auto {
        return placement::place(paths, &Snapshot::default(), want);
    }
    // Looked at and reserved in one step: another worktree made at the same
    // time may take the last room here, and the hosts must be measured then too.
    let terminals = our_terminals(client).unwrap_or_default();
    let here = snapshot_with(&terminals, client, config, host_folders, &[]);
    if let Some(placed) = placement::place_here_if_free(paths, &here) {
        return placed;
    }
    let (measured, unlisted) = match client.machine_list() {
        Ok(listed) => {
            let (hosts, more) = candidates_in(&listed, host_folders, allowed, eligible);
            let unlisted = more.then_some("not every host could be listed");
            // Asking the hosts for their clones can take a while, so the agents
            // are listed again. If they cannot be, they count as they did: with
            // none, this Mac and the hosts would seem to have room.
            let terminals = our_terminals(client).unwrap_or(terminals);
            (snapshot_with(&terminals, client, config, host_folders, &hosts), unlisted)
        }
        // Not measured again: herdr-core may not tell of the agents either now,
        // and this Mac would seem to have room.
        Err(_) => (here, Some("the hosts could not be listed")),
    };
    let mut placed = placement::place(paths, &measured, want);
    if let Placement::Here { busy: Some(busy) } = &mut placed.placement {
        busy.unlisted = unlisted;
    }
    placed
}

/// A fan-out contestant's worktree, wherever it was made.
#[derive(Clone, Debug, PartialEq)]
pub struct ContestantWorktree {
    /// The manager's id here; the `ssh://` path on a host.
    pub worktree_id: String,
    pub worktree_name: String,
    /// The local path, or `ssh://<machine>/<path>`.
    pub worktree_path: String,
    pub identity: Option<tempest_core::fan_out::WorktreeIdentity>,
    pub prepare_error: Option<String>,
    /// Secret values extracted while redacting `prepare_error` (in-memory only,
    /// never persisted) so a subsequent launch error can mask bare copies too.
    pub prepare_secrets: tempest_core::redact::CollectedSecrets,
    pub include_report: Option<tempest_core::worktree_include::WorktreeIncludeReport>,
    /// The host it is on; none for this Mac.
    pub machine: Option<String>,
    /// The clone there that it was made from.
    pub host_repo: Option<String>,
    /// When any stale PR checkout link at this path was cleared, unless that failed.
    pub pr_checkout_cleared_at: Option<std::time::Instant>,
}

impl ContestantWorktree {
    /// The run's prompt for the agent in it, whose repository is kept with
    /// `vcs` here.
    pub fn prompt(&self, vcs: tempest_core::types::VcsType, prompt: &str) -> String {
        match self.machine {
            Some(_) => host_worktrees::prompt_on_host(vcs, prompt.to_owned()),
            None => prompt.to_owned(),
        }
    }

    /// One made on this Mac.
    pub fn here(created: tempest_core::worktree::CreatedWorktree) -> ContestantWorktree {
        ContestantWorktree {
            identity: tempest_core::fan_out::WorktreeIdentity::capture(std::path::Path::new(
                &created.worktree.path,
            )),
            worktree_id: created.worktree.id,
            worktree_name: created.worktree.name,
            worktree_path: created.worktree.path,
            prepare_error: created.prepare_error,
            prepare_secrets: created.prepare_secrets,
            include_report: created.include_report.filter(|report| !report.is_empty()),
            machine: None,
            host_repo: None,
            pr_checkout_cleared_at: created.pr_checkout_at,
        }
    }
}

/// Why a fan-out run cannot go to the host it asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaceRefusal {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
}

/// A clone on a host that was verified before use, along with the probe it was
/// accepted for so it can be re-checked right before each contestant worktree is
/// made.
#[derive(Clone, Debug)]
struct CheckedClone {
    repo: hosts::HostRepo,
    probe: host_worktrees::RepoProbe,
}

fn sanitize_host_error(repo_path: &str, error: &str) -> String {
    let error = host_worktrees::without_secrets(error);
    let error = host_worktrees::without_sign_ins_of_path(repo_path, &error);
    let error = host_worktrees::without_sign_ins_of_path(
        &host_worktrees::without_secrets(repo_path),
        &error,
    );
    host_worktrees::without_secrets(&error)
}

/// Places the contestants of one fan-out run one by one, each counting
/// the ones before it: on this Mac until it is busy, then on the host
/// with the most room that the repository's settings allow, keeps a clone of
/// it and has the run's base commit (fetched once per host if need be). Asked
/// for this Mac or a named host instead ([`ContestantPlacer::wanting`]), every
/// contestant goes there.
pub struct ContestantPlacer<'a> {
    client: &'a HcClient,
    paths: &'a Paths,
    config: PlacementConfig,
    want: Want,
    host_folders: HostFolders,
    allowed: AutomaticHosts,
    repo_path: String,
    origin: Option<String>,
    base_commit: String,
    /// Each host asked, and its verified clone if it has the base commit.
    asked: std::cell::RefCell<BTreeMap<String, Option<CheckedClone>>>,
}

impl<'a> ContestantPlacer<'a> {
    pub fn new(
        client: &'a HcClient,
        paths: &'a Paths,
        config: PlacementConfig,
        allowed: AutomaticHosts,
        repo_path: &str,
        origin: Option<String>,
        base_commit: &str,
    ) -> ContestantPlacer<'a> {
        ContestantPlacer {
            client,
            paths,
            config,
            host_folders: HostFolders::load(paths),
            allowed,
            repo_path: repo_path.to_owned(),
            origin,
            base_commit: base_commit.to_owned(),
            want: Want::Auto,
            asked: Default::default(),
        }
    }

    /// Place every contestant as `want` says rather than automatically.
    pub fn wanting(mut self, want: Want) -> ContestantPlacer<'a> {
        self.want = want;
        self
    }

    /// The clone on `machine` that can take a contestant, if any. A host
    /// that cannot be asked is taken as having none.
    fn clone_on(&self, machine: &str) -> Option<CheckedClone> {
        self.clone_on_checked(machine).unwrap_or_else(|_| {
            self.asked.borrow_mut().insert(machine.to_owned(), None);
            None
        })
    }

    /// The clone on `machine` that can take a contestant, if any, or why
    /// the host could not be asked (which is not remembered).
    fn clone_on_checked(&self, machine: &str) -> Result<Option<CheckedClone>, String> {
        if let Some(known) = self.asked.borrow().get(machine) {
            return Ok(known.clone());
        }
        let listed = self
            .client
            .machine_list()
            .map_err(|error| host_worktrees::without_secrets(&error.to_string()))?;
        let known_machine = listed
            .named(machine)
            .map_err(|error| host_worktrees::without_secrets(&error.to_string()))?
            .ok_or_else(|| format!("{machine} is no longer one of the hosts"))?;
        if self.host_folders.is_another_machine(machine, &known_machine.target, &known_machine.id) {
            return Err(format!("{machine} is now the name of another machine"));
        }
        let runner = HcRunner { client: self.client.clone(), machine: machine.to_owned() };
        let known = tempest_core::host_worktrees::clone_to_use(
            &runner,
            &self.host_folders,
            machine,
            &self.repo_path,
            self.origin.as_deref(),
        )?;
        let found = match known.cloned() {
            Some(repo) => {
                // Only someone who named the host says that a clone which has
                // another remote now is still the right one.
                let probe = match self.want {
                    Want::Auto => Some(
                        tempest_core::host_worktrees::probe_same_clone(
                            &runner,
                            &repo,
                            self.origin.as_deref(),
                        )
                        .map_err(|error| sanitize_host_error(&repo.path, &error))?,
                    ),
                    _ => tempest_core::host_worktrees::probe_main_checkout_if_present(
                        &runner, &repo.path,
                    )
                    .map_err(|error| sanitize_host_error(&repo.path, &error))?,
                };
                match probe {
                    Some(probe) => tempest_core::host_worktrees::ensure_commit(
                        &runner,
                        &repo.path,
                        &self.base_commit,
                    )
                    .map_err(|error| sanitize_host_error(&repo.path, &error))?
                    .then_some(CheckedClone { repo, probe }),
                    None => None,
                }
            }
            None => None,
        };
        self.asked.borrow_mut().insert(machine.to_owned(), found.clone());
        Ok(found)
    }

    /// Whether the machine asked for can take the run's contestants: a
    /// named host must keep a clone of the repository that has, or can
    /// fetch, the base commit. Call it before making anything.
    pub fn check(&self) -> Result<(), PlaceRefusal> {
        let Want::Host(machine) = &self.want else {
            return Ok(());
        };
        match self.clone_on_checked(machine) {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(PlaceRefusal {
                status: 400,
                code: "host_repo_missing",
                message: format!(
                    "{machine} keeps no clone of the repository that has or can fetch the base commit {}. Make one worktree of it there from New Worktree in Tempest first (it clones the repository there), and push the base commit if only this Mac has it.",
                    short_commit(&self.base_commit)
                ),
            }),
            Err(error) => Err(PlaceRefusal {
                status: 503,
                code: "host_unreachable",
                message: format!("{machine} could not be asked about its clone: {error}"),
            }),
        }
    }

    /// With a host asked for, the worktree names and branches already
    /// taken in its clone, for the run's names to avoid. None otherwise:
    /// where automatic placement sends each contestant is not known yet.
    pub fn taken_names(
        &self,
    ) -> Result<Option<tempest_core::host_worktrees::TakenNames>, PlaceRefusal> {
        let Want::Host(machine) = &self.want else {
            return Ok(None);
        };
        self.check()?;
        let checked = self.clone_on(machine).expect("checked above");
        let runner = HcRunner { client: self.client.clone(), machine: machine.clone() };
        tempest_core::host_worktrees::taken_names(&runner, &checked.repo.path).map(Some).map_err(
            |error| PlaceRefusal {
                status: 503,
                code: "host_unreachable",
                message: format!(
                    "{machine} could not list its worktrees: {}",
                    sanitize_host_error(&checked.repo.path, &error)
                ),
            },
        )
    }

    /// Make one contestant's worktree: `make_here` makes it on this Mac,
    /// when that is where it goes.
    pub fn create(
        &self,
        worktree_name: &str,
        branch_name: &str,
        prepare_script: &str,
        make_here: impl FnOnce() -> Result<tempest_core::worktree::CreatedWorktree, String>,
    ) -> Result<ContestantWorktree, String> {
        self.check().map_err(|refusal| refusal.message)?;
        let placed = place_new_worktree(
            self.client,
            self.paths,
            &self.config,
            &self.host_folders,
            &self.allowed,
            &self.want,
            &|machine| self.clone_on(machine).is_some(),
        );
        let reservation = ReservationGuard::new(self.paths, placed.reservation);
        let Some((machine, checked)) = placed
            .placement
            .machine()
            .and_then(|machine| Some((machine.to_owned(), self.clone_on(machine)?)))
        else {
            let created = make_here()?;
            reservation.attach(&created.worktree.path);
            return Ok(ContestantWorktree::here(created));
        };
        let repo = &checked.repo;
        let runner = HcRunner { client: self.client.clone(), machine: machine.clone() };
        let made = tempest_core::host_worktrees::create_worktree_at_commit_checked(
            &runner,
            &repo.path,
            &checked.probe,
            worktree_name,
            branch_name,
            &self.base_commit,
        )
        .map_err(|error| {
            let error = sanitize_host_error(&repo.path, &error);
            format!("{machine}: {error}")
        })?;
        let path = hosts::host_path(&machine, &made.path).ok_or_else(|| {
            format!("{machine} made the worktree at {}, which Tempest cannot use", made.path)
        })?;
        reservation.attach(&path);
        let (prepare_error, prepare_secrets) = if prepare_script.trim().is_empty() {
            (None, tempest_core::redact::CollectedSecrets::default())
        } else {
            match tempest_core::host_worktrees::run_prepare_script_collecting(
                &runner,
                prepare_script,
                &made.path,
            ) {
                Ok(Some((said, secrets))) => (
                    Some(tempest_core::host_worktrees::without_sign_ins_of_path(&repo.path, &said)),
                    secrets,
                ),
                Ok(None) => (None, tempest_core::redact::CollectedSecrets::default()),
                Err((err, secrets)) => (
                    Some(tempest_core::host_worktrees::without_sign_ins_of_path(&repo.path, &err)),
                    secrets,
                ),
            }
        };
        Ok(ContestantWorktree {
            worktree_id: path.clone(),
            worktree_name: worktree_name.to_owned(),
            worktree_path: path,
            identity: None,
            prepare_error,
            prepare_secrets,
            include_report: None,
            machine: Some(machine),
            host_repo: Some(repo.path.clone()),
            pr_checkout_cleared_at: None,
        })
    }
}

fn short_commit(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

/// Read a `place` argument: `auto` (or nothing), `here`, or a host's name.
pub fn parse_want(place: Option<&str>) -> Want {
    match place.map(str::trim).filter(|place| !place.is_empty()) {
        None => Want::Auto,
        Some(place) if place.eq_ignore_ascii_case("auto") => Want::Auto,
        Some(place)
            if place.eq_ignore_ascii_case("here") || place.eq_ignore_ascii_case("local") =>
        {
            Want::Here
        }
        Some(machine) => Want::Host(machine.to_owned()),
    }
}

/// Lets a reservation go when dropped, unless it was named its worktree.
pub struct ReservationGuard {
    paths: Paths,
    id: Option<String>,
}

impl ReservationGuard {
    pub fn new(paths: &Paths, id: Option<String>) -> ReservationGuard {
        ReservationGuard { paths: paths.clone(), id }
    }

    /// The worktree was made: it holds the room from now on.
    pub fn attach(mut self, worktree: &str) {
        if let Some(id) = self.id.take() {
            placement::attach(&self.paths, &id, worktree);
        }
    }
}

impl Drop for ReservationGuard {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            placement::release(&self.paths, &id);
        }
    }
}

#[cfg(test)]
mod tests {
    use tempest_core::config::AutomaticHostsMode;

    use super::*;

    fn terminal(worktree: &str, kind: &str, state: Option<&str>, live: bool) -> HcTerminal {
        let mut labels = BTreeMap::from([
            (labels::OWNER.to_owned(), "1".to_owned()),
            (labels::KIND.to_owned(), kind.to_owned()),
            (labels::WORKTREE.to_owned(), worktree.to_owned()),
        ]);
        if let Some(state) = state {
            labels.insert(labels::STATUS.to_owned(), state.to_owned());
        }
        HcTerminal {
            address: "t1".to_owned(),
            state: if live { "live" } else { "finished" }.to_owned(),
            labels,
            ..HcTerminal::default()
        }
    }

    #[test]
    fn a_place_is_read_from_a_word() {
        assert_eq!(parse_want(None), Want::Auto);
        assert_eq!(parse_want(Some(" AUTO ")), Want::Auto);
        assert_eq!(parse_want(Some("here")), Want::Here);
        assert_eq!(parse_want(Some("box")), Want::Host("box".into()));
    }

    #[test]
    fn a_host_that_may_not_be_connected_is_told_of_and_not_asked() {
        let machine = |name: &str, state: &str| tempest_hc::Machine {
            name: name.into(),
            state: state.into(),
            ..Default::default()
        };
        let mut folders = HostFolders::default();
        for name in ["box", "vps", "nas"] {
            folders.set_takes_work(name, true);
        }
        let candidates = |other: tempest_hc::Machine, allowed: &AutomaticHosts| {
            let machines = vec![machine("box", "connected"), other];
            let listed = MachineList { machines, unread: Vec::new() };
            candidates_in(&listed, &folders, allowed, &|name| {
                assert_eq!(name, "box", "is asked");
                true
            })
        };
        let any = AutomaticHosts::default();
        let found = |more| (vec!["box".to_owned()], more);
        assert_eq!(candidates(machine("vps", ""), &any), found(true));
        assert_eq!(candidates(machine("vps", "resting"), &any), found(true));
        // It is known of these that they would not do.
        assert_eq!(candidates(machine("nas", "unreachable"), &any), found(false));
        assert_eq!(candidates(machine("mac", ""), &any), found(false));
        let only_box =
            AutomaticHosts { mode: AutomaticHostsMode::Selected, hosts: vec!["box".into()] };
        assert_eq!(candidates(machine("vps", ""), &only_box), found(false));
    }

    #[test]
    fn agents_are_counted_on_the_machine_their_worktree_is_on() {
        let terminals = [
            terminal("/Users/me/wt", "claude", Some("working"), true),
            terminal("/Users/me/wt2", "codex", Some("idle"), true),
            terminal("ssh://box/home/me/wt", "claude", None, true),
            terminal("ssh://box/home/me/wt3", "pi", Some("idle"), true),
            // Not agents, or not running.
            terminal("/Users/me/wt", "shell", None, true),
            terminal("ssh://box/home/me/old", "claude", Some("working"), false),
        ];
        let (counts, occupied) = count_agents(&terminals);
        assert_eq!(counts[&None], AgentCounts { working: 1, live: 2 });
        // One that has not said what it is doing counts as working.
        assert_eq!(counts[&Some("box".to_owned())], AgentCounts { working: 1, live: 2 });
        assert!(occupied.contains("ssh://box/home/me/wt"));
        assert!(!occupied.contains("ssh://box/home/me/old"));
    }

    #[test]
    fn sanitize_host_error_hides_password_after_token_redaction() {
        let repo = "/srv/ptk_abcdefgh:orchid@forge.test/app";
        let error = format!("{repo} is not a Git repository's main checkout");
        let clean = sanitize_host_error(repo, &error);
        assert!(!clean.contains("ptk_abcdefgh"), "{clean}");
        assert!(!clean.contains("orchid"), "{clean}");
        assert!(clean.contains("forge.test/app"), "{clean}");

        // A query in the clone path does not keep a query in another URL from being redacted.
        let query_repo = "/srv/app?a=1";
        let query_error = "/srv/app?a=1 failed at https://host.test/app?a=1&secret=topsecret";
        let clean_query = sanitize_host_error(query_repo, query_error);
        assert!(!clean_query.contains("topsecret"), "{clean_query}");
        assert!(!clean_query.contains("?a=1"), "{clean_query}");
    }

    #[test]
    fn hc_runner_collects_prepare_error_secrets_for_fan_out_launch_redaction() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::os::unix::net::UnixListener;

        let dir = tempfile::Builder::new().prefix("hc-prep").tempdir_in("/tmp").unwrap();
        let socket = dir.path().join("s.sock");
        let listener = UnixListener::bind(&socket).unwrap();

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut hello = String::new();
            reader.read_line(&mut hello).unwrap();
            stream.write_all(b"{\"result\":{\"framed\":true}}\n").unwrap();

            let mut header = [0u8; 9];
            reader.read_exact(&mut header).unwrap();
            let len = u32::from_le_bytes(header[5..9].try_into().unwrap()) as usize;
            let mut payload = vec![0u8; len];
            reader.read_exact(&mut payload).unwrap();
            let call: serde_json::Value = serde_json::from_slice(&payload).unwrap();
            let reply = serde_json::json!({
                "id": call["id"],
                "error": {
                    "code": 1,
                    "message": "NPM_TOKEN=sample-value-12345"
                }
            });
            let bytes = reply.to_string().into_bytes();
            let mut frame = Vec::with_capacity(9 + bytes.len());
            frame.extend_from_slice(&0u32.to_le_bytes());
            frame.push(0u8);
            frame.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            frame.extend_from_slice(&bytes);
            let _ = stream.write_all(&frame);
        });

        let client = HcClient::connect_socket(&socket).unwrap();
        let runner = HcRunner { client, machine: "box".to_owned() };
        let (prepare_err, prepare_secrets) =
            host_worktrees::run_prepare_script_collecting(&runner, "make", "/srv/wt").unwrap_err();
        drop(runner);
        server.join().unwrap();

        assert_eq!(prepare_err, "box: NPM_TOKEN=…");

        let mut contestant = tempest_core::fan_out::FanOutContestant {
            id: "c1".into(),
            agent: AgentKind::Claude,
            model: None,
            effort: None,
            worktree_id: "ssh://box/srv/wt".into(),
            worktree_name: "wt".into(),
            worktree_path: "ssh://box/srv/wt".into(),
            branch_name: "wt".into(),
            worktree_identity: None,
            host_repo: Some("/srv/repo".into()),
            agent_id: None,
            prepare_error: Some(prepare_err),
            launch_error: Some("launch failed: sample-value-12345".into()),
            worktree_include: None,
        };
        contestant.redact_secrets_with_extra(&prepare_secrets);
        assert_eq!(contestant.prepare_error.as_deref(), Some("box: NPM_TOKEN=…"));
        assert_eq!(contestant.launch_error.as_deref(), Some("launch failed: …"));
    }
}
