//! Where a new worktree goes when this Mac is busy.
//!
//! A machine is busy when its load for each core, the number of agents
//! working on it, or the number of agent sessions open on it is over a
//! limit. A new worktree then goes to the host that takes work with the
//! most room left, measured against that host's own limits; with none, it
//! stays here. Nothing is sent anywhere unless the user has said a host
//! takes work (`hosts.json`, `takesWork`).
//!
//! Load averages and agent states lag behind a placement by a minute or
//! more, so each placement is also written down as a reservation
//! (`placement-reservations.json`, shared by the app and every `tempest`
//! process). A reservation counts as one agent starting on its machine
//! until an agent's terminal is open in its worktree (from then on that
//! terminal is counted itself) or [`RESERVATION_TTL_MS`] has passed. Two
//! worktrees made back to back therefore see each other.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::config::Paths;

/// The limits, in `config.json` under `placement`, and a host's own in
/// `hosts.json` under its `hostSettings` (each one there, when set,
/// replaces the one in `config.json` for that host).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PlacementConfig {
    /// The one-minute load average for each core above which a machine is
    /// busy. [`DEFAULT_MAX_LOAD_PER_CORE`] when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_load_per_core: Option<f64>,
    /// The number of agents working (or starting) on a machine at which it
    /// is busy. [`DEFAULT_MAX_WORKING_AGENTS`] when absent; 0 for no such
    /// limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_working_agents: Option<u32>,
    /// The number of agent sessions open on a machine, working or not, at
    /// which it is busy. [`DEFAULT_MAX_LIVE_AGENTS`] when absent; 0 for no
    /// such limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_live_agents: Option<u32>,
}

// `PlacementConfig` sits in `HostSettings`, which is `Eq`; the one float is
// never NaN once read (see `limits`), and equality is only used to tell
// whether settings are all defaults.
impl Eq for PlacementConfig {}

pub const DEFAULT_MAX_LOAD_PER_CORE: f64 = 1.0;
pub const DEFAULT_MAX_WORKING_AGENTS: u32 = 6;
pub const DEFAULT_MAX_LIVE_AGENTS: u32 = 12;

/// The limits in force.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limits {
    pub max_load_per_core: f64,
    /// None for no limit.
    pub max_working_agents: Option<u32>,
    /// None for no limit.
    pub max_live_agents: Option<u32>,
}

fn agent_limit(set: Option<u32>, default: u32) -> Option<u32> {
    match set {
        Some(0) => None,
        Some(agents) => Some(agents),
        None => Some(default),
    }
}

impl PlacementConfig {
    pub fn limits(&self) -> Limits {
        let load = self
            .max_load_per_core
            .filter(|load| load.is_finite() && *load > 0.0)
            .unwrap_or(DEFAULT_MAX_LOAD_PER_CORE);
        Limits {
            max_load_per_core: load.clamp(0.1, 64.0),
            max_working_agents: agent_limit(self.max_working_agents, DEFAULT_MAX_WORKING_AGENTS),
            max_live_agents: agent_limit(self.max_live_agents, DEFAULT_MAX_LIVE_AGENTS),
        }
    }

    /// These limits with a host's own laid over them.
    pub fn with_overrides(&self, own: Option<&PlacementConfig>) -> PlacementConfig {
        let Some(own) = own else {
            return self.clone();
        };
        PlacementConfig {
            max_load_per_core: own
                .max_load_per_core
                .filter(|load| load.is_finite() && *load > 0.0)
                .or(self.max_load_per_core),
            max_working_agents: own.max_working_agents.or(self.max_working_agents),
            max_live_agents: own.max_live_agents.or(self.max_live_agents),
        }
    }

    pub fn is_empty(&self) -> bool {
        *self == PlacementConfig::default()
    }
}

/// How hard a machine is working.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MachineLoad {
    /// The one-minute load average.
    pub load: f64,
    pub cores: u32,
    /// Agents of this Tempest working there now, counting those that have
    /// not yet said what they are doing.
    pub working_agents: u32,
    /// Agents of this Tempest with a session open there, whatever they are
    /// doing.
    pub live_agents: u32,
    /// Worktrees placed there recently that have no agent open yet.
    pub starting: u32,
}

impl MachineLoad {
    pub fn per_core(&self) -> f64 {
        self.load / f64::from(self.cores.max(1))
    }

    /// Agents working, or about to.
    pub fn committed_working(&self) -> u32 {
        self.working_agents.saturating_add(self.starting)
    }

    /// Agent sessions open, or about to be.
    pub fn committed_live(&self) -> u32 {
        self.live_agents.saturating_add(self.starting)
    }

    /// How full the machine is against `limits`: the largest of its load,
    /// working agents and open sessions, each as a share of its limit. At
    /// or over 1 on the agent counts, or over 1 on load, it is busy.
    pub fn utilization(&self, limits: &Limits) -> f64 {
        let mut share = self.per_core() / limits.max_load_per_core;
        if let Some(most) = limits.max_working_agents {
            share = share.max(f64::from(self.committed_working()) / f64::from(most.max(1)));
        }
        if let Some(most) = limits.max_live_agents {
            share = share.max(f64::from(self.committed_live()) / f64::from(most.max(1)));
        }
        share
    }

    /// Why the machine counts as busy, in words for the user; none when
    /// it is not.
    pub fn busy_reason(&self, limits: &Limits) -> Option<String> {
        if self.per_core() > limits.max_load_per_core {
            return Some(format!(
                "load {:.1} on {} {}",
                self.load,
                self.cores,
                if self.cores == 1 { "core" } else { "cores" }
            ));
        }
        if let Some(most) = limits.max_working_agents
            && self.committed_working() >= most
        {
            return Some(agents_phrase(self.working_agents, self.starting, "working"));
        }
        if let Some(most) = limits.max_live_agents
            && self.committed_live() >= most
        {
            return Some(agents_phrase(self.live_agents, self.starting, "open"));
        }
        None
    }
}

fn agents_phrase(count: u32, starting: u32, doing: &str) -> String {
    let agents = |n: u32| if n == 1 { "agent" } else { "agents" };
    match (count, starting) {
        (_, 0) => format!("{count} {} {doing}", agents(count)),
        (0, _) => format!("{starting} {} starting", agents(starting)),
        _ => format!("{count} {} {doing}, {starting} starting", agents(count)),
    }
}

/// This Mac's load, agents not yet counted. None where the system will
/// not say.
pub fn local_load() -> Option<MachineLoad> {
    let mut averages = [0f64; 3];
    // SAFETY: the pointer is to three doubles, and three are asked for.
    let filled = unsafe { libc::getloadavg(averages.as_mut_ptr(), 3) };
    if filled < 1 {
        return None;
    }
    let cores = std::thread::available_parallelism().map_or(1, |cores| cores.get() as u32);
    Some(MachineLoad { load: averages[0], cores, ..MachineLoad::default() })
}

/// Prints a machine's `uptime` line and, on a line of its own, how many
/// cores it has. POSIX `sh`; works on Linux, macOS and in Git for Windows.
///
/// Windows has no load average: how many of its processors were kept busy over
/// one second stands in for it. What waits for one is not counted there, so
/// when next to none is idle, one more than there are is said: a machine with
/// nothing to spare is over the usual limit of one for each.
pub const LOAD_SCRIPT: &str = r#"case $(uname -s) in
MINGW*|MSYS*|CYGWIN*)
  { head -n 1 /proc/stat; sleep 1; head -n 1 /proc/stat; } |
    awk -v cores="$NUMBER_OF_PROCESSORS" '
      { was_busy = busy; was = all; busy = $2 + $3 + $4; all = busy + $5 }
      END {
        if (NR < 2 || all <= was) exit 1
        share = (busy - was_busy) / (all - was)
        load = share * cores
        if (share > 0.95) load = cores + 1
        printf "load average: %.2f\n%d\n", load, cores
      }'
  exit ;;
esac
LC_ALL=C uptime
getconf _NPROCESSORS_ONLN 2>/dev/null || getconf NPROCESSORS_ONLN 2>/dev/null || echo 1"#;

/// Read what [`LOAD_SCRIPT`] printed. Agents are not counted.
pub fn parse_load(text: &str) -> Option<MachineLoad> {
    let mut lines = text.lines().filter(|line| !line.trim().is_empty());
    let uptime = lines.next()?;
    // "load average: 0.52, 0.58, 0.59" on Linux, "load averages: 1.90 2.05 2.11" on macOS.
    let after = uptime.rsplit_once("load average")?.1;
    let after = after.trim_start_matches('s').trim_start_matches(':');
    let first = after.split([',', ' ']).find(|part| !part.is_empty())?;
    let load: f64 = first.trim().parse().ok()?;
    let cores: u32 = lines.next().and_then(|line| line.trim().parse().ok()).unwrap_or(1);
    (load.is_finite() && load >= 0.0).then_some(MachineLoad {
        load,
        cores: cores.max(1),
        ..MachineLoad::default()
    })
}

/// A host that could take a new worktree.
#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub machine: String,
    /// None when it could not be asked.
    pub load: Option<MachineLoad>,
    /// Its limits: `config.json`'s with its own laid over them.
    pub limits: Limits,
}

/// Why a new worktree stays on this Mac though the Mac is busy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BusyHere {
    /// Why this Mac counts as busy.
    pub because: String,
    /// The hosts that take work but whose load could not be read. They may
    /// well have room; the other hosts have none.
    pub unread: Vec<String>,
    /// Why there may be hosts that were not measured, if there may be. Whoever
    /// asked which there are says so: [`choose`] is only given those found.
    pub unlisted: Option<&'static str>,
}

impl BusyHere {
    /// What is wrong with the hosts, to follow "no host that …".
    pub fn no_room(&self) -> String {
        let unread = self.unread.split_last().map(|(last, others)| match others {
            [] => format!("the load of {last} could not be read"),
            others => format!("the load of {} and {last} could not be read", others.join(", ")),
        });
        let why: Vec<String> = unread.into_iter().chain(self.unlisted.map(str::to_owned)).collect();
        if why.is_empty() {
            return "has room".to_owned();
        }
        format!("is known to have room ({})", why.join(", and "))
    }
}

/// Where a new worktree should be made.
#[derive(Clone, Debug, PartialEq)]
pub enum Placement {
    /// On this Mac. `busy` is there when it would rather not have been: it
    /// is busy, and no host is known to have room.
    Here { busy: Option<BusyHere> },
    /// On a host. `because` says why this Mac was passed over; none when
    /// the host was asked for by name.
    Host { machine: String, because: Option<String> },
}

impl Placement {
    pub fn machine(&self) -> Option<&str> {
        match self {
            Placement::Here { .. } => None,
            Placement::Host { machine, .. } => Some(machine),
        }
    }
}

/// Choose. `candidates` are the connected hosts that take work.
pub fn choose(
    local: Option<MachineLoad>,
    local_limits: &Limits,
    candidates: &[Candidate],
) -> Placement {
    let Some(because) = local.and_then(|load| load.busy_reason(local_limits)) else {
        return Placement::Here { busy: None };
    };
    match roomiest(candidates) {
        Some(machine) => Placement::Host { machine: machine.to_owned(), because: Some(because) },
        None => {
            let unread = candidates.iter().filter(|candidate| candidate.load.is_none());
            let unread = unread.map(|candidate| candidate.machine.clone()).collect();
            Placement::Here { busy: Some(BusyHere { because, unread, unlisted: None }) }
        }
    }
}

/// The host with the most room, of those that are not busy.
fn roomiest(candidates: &[Candidate]) -> Option<&str> {
    candidates
        .iter()
        .filter_map(|candidate| Some((candidate, candidate.load?)))
        .filter(|(candidate, load)| load.busy_reason(&candidate.limits).is_none())
        .min_by(|(a_host, a), (b_host, b)| {
            a.utilization(&a_host.limits)
                .total_cmp(&b.utilization(&b_host.limits))
                .then(a.committed_live().cmp(&b.committed_live()))
                .then(a_host.machine.cmp(&b_host.machine))
        })
        .map(|(candidate, _)| candidate.machine.as_str())
}

// --- Reservations ---

/// How long a placement counts as an agent starting when no agent has
/// opened in its worktree.
pub const RESERVATION_TTL_MS: u64 = 10 * 60 * 1000;

const RESERVATIONS_FILE: &str = "placement-reservations.json";
const RESERVATIONS_LOCK: &str = ".placement-reservations.lock";
/// How often letting a reservation go is tried again while the lock is held.
const RELEASE_RETRY: Duration = Duration::from_millis(100);
const MAX_RESERVATIONS_BYTES: usize = 1024 * 1024;

/// One placement not yet seen through.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Reservation {
    pub id: String,
    /// None for this Mac.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    /// The worktree made for it, as agents' terminals name it (a host's in
    /// `ssh://` form), once made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    pub at_ms: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Ledger {
    entries: Vec<Reservation>,
}

/// What a placement is decided on, measured outside the lock.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    /// This Mac, agents counted; none if it could not be measured.
    pub local: Option<MachineLoad>,
    pub local_limits: Option<Limits>,
    /// The hosts that take work, agents counted.
    pub hosts: Vec<Candidate>,
    /// Worktrees (as terminals name them) with an agent's terminal open.
    pub occupied: HashSet<String>,
}

/// Where the caller wants a worktree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Want {
    /// Here, unless this Mac is busy and a host has room.
    Auto,
    Here,
    Host(String),
}

fn load_ledger(paths: &Paths) -> Ledger {
    // A placement is advice: a file that cannot be read is started over.
    crate::fan_out::read_private_file_bounded(
        paths.root(),
        RESERVATIONS_FILE,
        MAX_RESERVATIONS_BYTES,
    )
    .ok()
    .flatten()
    .and_then(|bytes| serde_json::from_slice(&bytes).ok())
    .unwrap_or_default()
}

fn save_ledger(paths: &Paths, ledger: &Ledger) -> std::io::Result<()> {
    let bytes = serde_json::to_vec_pretty(ledger).map_err(std::io::Error::other)?;
    crate::fan_out::write_private_atomic(paths.root(), RESERVATIONS_FILE, &bytes)
}

fn prune(ledger: &mut Ledger, occupied: &HashSet<String>, now: u64) {
    ledger.entries.retain(|entry| {
        now.saturating_sub(entry.at_ms) < RESERVATION_TTL_MS
            && !entry.worktree.as_ref().is_some_and(|worktree| occupied.contains(worktree))
    });
}

/// Count each reservation as an agent starting on its machine.
fn with_reservations(snapshot: &Snapshot, ledger: &Ledger) -> Snapshot {
    let mut counted = snapshot.clone();
    for entry in &ledger.entries {
        match &entry.machine {
            None => {
                if let Some(local) = &mut counted.local {
                    local.starting += 1;
                }
            }
            Some(machine) => {
                if let Some(load) = counted
                    .hosts
                    .iter_mut()
                    .find(|candidate| candidate.machine == *machine)
                    .and_then(|candidate| candidate.load.as_mut())
                {
                    load.starting += 1;
                }
            }
        }
    }
    counted
}

fn decide(counted: &Snapshot, want: &Want) -> Placement {
    let local_limits = counted.local_limits.unwrap_or_else(|| PlacementConfig::default().limits());
    match want {
        Want::Auto => choose(counted.local, &local_limits, &counted.hosts),
        Want::Here => Placement::Here { busy: None },
        Want::Host(machine) => Placement::Host { machine: machine.clone(), because: None },
    }
}

/// The snapshot with the reservations now on file counted, for showing. Not
/// to be decided on: [`place`] and the like count them themselves.
pub fn counted(paths: &Paths, snapshot: &Snapshot) -> Snapshot {
    let mut ledger = load_ledger(paths);
    prune(&mut ledger, &snapshot.occupied, crate::time::now_ms());
    with_reservations(snapshot, &ledger)
}

/// A placement, and the reservation that holds its machine's room.
#[derive(Clone, Debug, PartialEq)]
pub struct Placed {
    pub placement: Placement,
    /// None when the reservation could not be written down: the placement
    /// stands, but the next one will not see it.
    pub reservation: Option<String>,
}

/// Choose where a worktree goes, counting the placements other Tempest
/// processes have made, and write this one down before anyone else
/// chooses. Blocks briefly on a lock: keep it off the main thread.
pub fn place(paths: &Paths, snapshot: &Snapshot, want: &Want) -> Placed {
    let decided = reserve(paths, snapshot, |counted| Some(decide(counted, want)));
    decided.expect("a placement is always decided on")
}

/// Choose a host for work that this Mac cannot do, however busy this Mac
/// is, and write it down as [`place`] does. None when every host in the
/// snapshot is busy or could not be measured.
pub fn place_on_host(paths: &Paths, snapshot: &Snapshot) -> Option<Placed> {
    reserve(paths, snapshot, |counted| {
        let machine = roomiest(&counted.hosts)?.to_owned();
        Some(Placement::Host { machine, because: None })
    })
}

/// Reserve room on this Mac if it is not busy, counting the reservations on
/// file. Returns `None` without writing a reservation when this Mac is over
/// its limits.
pub fn place_here_if_free(paths: &Paths, snapshot: &Snapshot) -> Option<Placed> {
    reserve(paths, snapshot, |counted| match decide(counted, &Want::Auto) {
        here @ Placement::Here { busy: None } => Some(here),
        _ => None,
    })
}

/// Decide on `snapshot` with the reservations on file counted, and write
/// down what was decided, if anything was.
fn reserve(
    paths: &Paths,
    snapshot: &Snapshot,
    decide: impl FnOnce(&Snapshot) -> Option<Placement>,
) -> Option<Placed> {
    let Ok(_lock) = crate::fan_out::acquire_private_lock(paths, RESERVATIONS_LOCK) else {
        let placement = decide(&counted(paths, snapshot))?;
        return Some(Placed { placement, reservation: None });
    };
    let now = crate::time::now_ms();
    let mut ledger = load_ledger(paths);
    prune(&mut ledger, &snapshot.occupied, now);
    let placement = decide(&with_reservations(snapshot, &ledger))?;
    let id = uuid::Uuid::new_v4().to_string();
    ledger.entries.push(Reservation {
        id: id.clone(),
        machine: placement.machine().map(str::to_owned),
        worktree: None,
        at_ms: now,
    });
    let reservation = save_ledger(paths, &ledger).ok().map(|()| id);
    Some(Placed { placement, reservation })
}

/// Name the worktree made for a reservation, so that it is let go once an
/// agent opens there.
pub fn attach(paths: &Paths, reservation: &str, worktree: &str) {
    let Ok(_lock) = crate::fan_out::acquire_private_lock(paths, RESERVATIONS_LOCK) else {
        return;
    };
    let mut ledger = load_ledger(paths);
    if let Some(entry) = ledger.entries.iter_mut().find(|entry| entry.id == reservation) {
        entry.worktree = Some(worktree.to_owned());
        let _ = save_ledger(paths, &ledger);
    }
}

/// Let a reservation go: its worktree was not made after all.
pub fn release(paths: &Paths, reservation: &str) {
    release_those(paths, &|entry| entry.id == reservation);
}

/// Let go what a worktree that was deleted still held, as one no agent was
/// seen in does.
pub fn release_worktree(paths: &Paths, worktree: &str) {
    release_those(paths, &|entry| entry.worktree.as_deref() == Some(worktree));
}

/// Let go of the reservations that `let_go` picks. When another process holds the
/// lock for longer than is waited here, a thread goes on trying, so that they
/// are not counted until they run out. It ends with this process.
fn release_those(paths: &Paths, let_go: &dyn Fn(&Reservation) -> bool) {
    match crate::fan_out::acquire_private_lock(paths, RESERVATIONS_LOCK) {
        Ok(_lock) => remove_entries(paths, let_go),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
            // Which they are is settled now: by the time the lock is free, a
            // worktree can have been made again where one was deleted, and its
            // reservation is not to be let go.
            let picked = load_ledger(paths).entries.into_iter().filter(let_go);
            let ids: Vec<String> = picked.map(|entry| entry.id).collect();
            if ids.is_empty() {
                return;
            }
            let paths = paths.clone();
            std::thread::spawn(move || {
                // After that they have run out.
                let until = Instant::now() + Duration::from_millis(RESERVATION_TTL_MS);
                while Instant::now() < until {
                    std::thread::sleep(RELEASE_RETRY);
                    match crate::fan_out::try_acquire_private_lock(&paths, RESERVATIONS_LOCK) {
                        Ok(_lock) => {
                            return remove_entries(&paths, &|entry| ids.contains(&entry.id));
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                        Err(_) => return,
                    }
                }
            });
        }
        Err(_) => {}
    }
}

/// Take entries out of the ledger, whose lock the caller holds.
fn remove_entries(paths: &Paths, let_go: &dyn Fn(&Reservation) -> bool) {
    let mut ledger = load_ledger(paths);
    let before = ledger.entries.len();
    ledger.entries.retain(|entry| !let_go(entry));
    if ledger.entries.len() != before {
        let _ = save_ledger(paths, &ledger);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(load: f64, cores: u32, working_agents: u32) -> MachineLoad {
        MachineLoad { load, cores, working_agents, live_agents: working_agents, starting: 0 }
    }

    fn limits(load: f64, working: u32) -> Limits {
        Limits { max_load_per_core: load, max_working_agents: Some(working), max_live_agents: None }
    }

    fn host(machine: &str, at: Option<MachineLoad>) -> Candidate {
        Candidate { machine: machine.to_owned(), load: at, limits: limits(1.0, 4) }
    }

    #[test]
    fn limits_have_defaults_and_refuse_nonsense() {
        let limits = PlacementConfig::default().limits();
        assert_eq!(limits.max_load_per_core, DEFAULT_MAX_LOAD_PER_CORE);
        assert_eq!(limits.max_working_agents, Some(DEFAULT_MAX_WORKING_AGENTS));
        assert_eq!(limits.max_live_agents, Some(DEFAULT_MAX_LIVE_AGENTS));
        let set = PlacementConfig {
            max_load_per_core: Some(2.5),
            max_working_agents: Some(0),
            max_live_agents: Some(0),
        };
        assert_eq!(
            set.limits(),
            Limits { max_load_per_core: 2.5, max_working_agents: None, max_live_agents: None }
        );
        let bad = PlacementConfig { max_load_per_core: Some(f64::NAN), ..Default::default() };
        assert_eq!(bad.limits().max_load_per_core, DEFAULT_MAX_LOAD_PER_CORE);
        // What is not set is not written.
        assert_eq!(serde_json::to_string(&PlacementConfig::default()).unwrap(), "{}");
    }

    #[test]
    fn a_hosts_own_limits_replace_the_ones_in_config() {
        let config = PlacementConfig {
            max_load_per_core: Some(1.5),
            max_working_agents: Some(6),
            max_live_agents: None,
        };
        let own = PlacementConfig {
            max_working_agents: Some(20),
            max_load_per_core: Some(f64::NAN),
            ..Default::default()
        };
        let merged = config.with_overrides(Some(&own));
        assert_eq!(merged.max_working_agents, Some(20));
        assert_eq!(merged.max_load_per_core, Some(1.5));
        assert_eq!(merged.max_live_agents, None);
        assert_eq!(config.with_overrides(None), config);
    }

    #[test]
    fn a_machine_is_busy_by_load_working_agents_or_open_sessions() {
        let limits = Limits {
            max_load_per_core: 1.0,
            max_working_agents: Some(4),
            max_live_agents: Some(8),
        };
        assert_eq!(load(7.9, 8, 0).busy_reason(&limits), None);
        assert_eq!(load(12.34, 8, 0).busy_reason(&limits).as_deref(), Some("load 12.3 on 8 cores"));
        assert_eq!(load(0.5, 8, 4).busy_reason(&limits).as_deref(), Some("4 agents working"));
        // Agents starting count as working.
        let starting = MachineLoad { starting: 2, ..load(0.5, 8, 2) };
        assert_eq!(starting.busy_reason(&limits).as_deref(), Some("2 agents working, 2 starting"));
        let only_starting = MachineLoad { starting: 4, ..load(0.5, 8, 0) };
        assert_eq!(only_starting.busy_reason(&limits).as_deref(), Some("4 agents starting"));
        // Idle sessions count against the sessions limit only.
        let idle = MachineLoad { live_agents: 8, ..load(0.5, 8, 1) };
        assert_eq!(idle.busy_reason(&limits).as_deref(), Some("8 agents open"));
        let no_agent_limit =
            Limits { max_load_per_core: 1.0, max_working_agents: None, max_live_agents: None };
        assert_eq!(load(0.5, 8, 40).busy_reason(&no_agent_limit), None);
    }

    #[test]
    fn utilization_is_the_fullest_of_load_and_agents() {
        let limits = Limits {
            max_load_per_core: 2.0,
            max_working_agents: Some(10),
            max_live_agents: Some(20),
        };
        // Load 1.0 per core of 2.0: half full.
        assert_eq!(load(8.0, 8, 0).utilization(&limits), 0.5);
        // 8 of 10 working: fuller than its load.
        assert_eq!(load(0.0, 8, 8).utilization(&limits), 0.8);
        // 15 of 20 open.
        let open = MachineLoad { live_agents: 15, ..load(0.0, 8, 0) };
        assert_eq!(open.utilization(&limits), 0.75);
    }

    #[test]
    fn uptime_is_read_on_linux_and_macos() {
        let at = |load, cores| MachineLoad { load, cores, ..MachineLoad::default() };
        let linux = " 10:14:02 up 12 days,  3:01,  2 users,  load average: 0.52, 0.58, 0.59\n16\n";
        assert_eq!(parse_load(linux), Some(at(0.52, 16)));
        let mac = "10:14  up 3 days, 12:01, 4 users, load averages: 11.90 2.05 2.11\n10\n";
        assert_eq!(parse_load(mac), Some(at(11.9, 10)));
        // No core count: one is assumed, which errs towards busy.
        assert_eq!(parse_load("up 1 day, load average: 3.00, 1.00, 1.00\n"), Some(at(3.0, 1)));
        assert_eq!(parse_load("no such thing\n4\n"), None);
        assert_eq!(parse_load(""), None);
    }

    #[test]
    fn this_mac_reports_a_load() {
        let here = local_load().expect("getloadavg answers on macOS and Linux");
        assert!(here.load >= 0.0 && here.cores >= 1);
        assert_eq!(here.working_agents, 0);
    }

    #[test]
    fn work_stays_here_until_this_mac_is_busy_then_goes_to_the_host_with_most_room() {
        let here = limits(1.0, 4);
        let hosts = [
            host("big", Some(load(8.0, 32, 1))),
            host("small", Some(load(0.2, 2, 0))),
            host("swamped", Some(load(40.0, 8, 0))),
            host("silent", None),
        ];
        // Not busy: here, whatever the hosts are doing.
        assert_eq!(choose(Some(load(2.0, 8, 1)), &here, &hosts), Placement::Here { busy: None });
        // Unknown: here.
        assert_eq!(choose(None, &here, &hosts), Placement::Here { busy: None });
        // Busy: "small" is at 0.1 load per core and no agents; "big" is at
        // 0.25 for load and 1 of 4 agents. The emptier wins.
        assert_eq!(
            choose(Some(load(20.0, 8, 1)), &here, &hosts),
            Placement::Host {
                machine: "small".into(),
                because: Some("load 20.0 on 8 cores".into())
            }
        );
        // Busy, and every host is busy or cannot be asked: here, saying so,
        // and which could not be asked.
        let stays = |because: &str, unread: &[&str]| Placement::Here {
            busy: Some(BusyHere {
                because: because.into(),
                unread: unread.iter().map(|machine| (*machine).to_owned()).collect(),
                unlisted: None,
            }),
        };
        assert_eq!(
            choose(Some(load(1.0, 8, 5)), &here, &hosts[2..]),
            stays("5 agents working", &["silent"])
        );
        assert_eq!(
            choose(Some(load(20.0, 8, 0)), &here, &hosts[2..3]),
            stays("load 20.0 on 8 cores", &[])
        );
        assert_eq!(choose(Some(load(20.0, 8, 0)), &here, &[]), stays("load 20.0 on 8 cores", &[]));
    }

    #[test]
    fn a_host_that_could_not_be_measured_is_not_said_to_be_full() {
        let busy = |unread: &[&str], unlisted| {
            let unread = unread.iter().map(|machine| (*machine).to_owned()).collect();
            BusyHere { because: "5 agents working".into(), unread, unlisted }
        };
        let no_room = |unread: &[&str]| busy(unread, None).no_room();
        assert_eq!(no_room(&[]), "has room");
        assert_eq!(no_room(&["box"]), "is known to have room (the load of box could not be read)");
        assert!(no_room(&["box", "vps"]).contains("the load of box and vps could"));
        assert!(no_room(&["a", "b", "c"]).contains("the load of a, b and c could"));
        assert_eq!(
            busy(&[], Some("the hosts could not be listed")).no_room(),
            "is known to have room (the hosts could not be listed)"
        );
        assert_eq!(
            busy(&["box"], Some("not every host could be listed")).no_room(),
            "is known to have room (the load of box could not be read, and not every host could be listed)"
        );
    }

    #[test]
    fn a_host_near_its_agent_limit_loses_to_one_with_more_room_whatever_their_load() {
        let here = limits(1.0, 4);
        // "roomy" has more load per core but lets 20 agents work; "tight"
        // is quiet but has 3 of its 4 agents working.
        let roomy = Candidate {
            machine: "roomy".into(),
            load: Some(load(16.0, 32, 2)),
            limits: limits(1.0, 20),
        };
        let tight = Candidate {
            machine: "tight".into(),
            load: Some(load(0.1, 32, 3)),
            limits: limits(1.0, 4),
        };
        assert_eq!(choose(Some(load(0.0, 8, 4)), &here, &[tight, roomy]).machine(), Some("roomy"));
    }

    fn scratch_paths() -> (tempfile::TempDir, Paths) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("config");
        std::fs::create_dir_all(&root).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        (dir, Paths::new(root))
    }

    fn busy_here_two_hosts() -> Snapshot {
        Snapshot {
            local: Some(load(0.0, 8, 4)),
            local_limits: Some(limits(1.0, 4)),
            hosts: vec![
                Candidate {
                    machine: "a".into(),
                    load: Some(load(0.0, 8, 0)),
                    limits: limits(1.0, 2),
                },
                Candidate {
                    machine: "b".into(),
                    load: Some(load(0.0, 8, 0)),
                    limits: limits(1.0, 2),
                },
            ],
            occupied: HashSet::new(),
        }
    }

    #[test]
    fn placements_made_back_to_back_spread_out_and_then_stop() {
        let (_dir, paths) = scratch_paths();
        let snapshot = busy_here_two_hosts();
        // The same measurements each time, as when several worktrees are
        // made before any load average moves.
        let picks: Vec<Option<String>> = (0..5)
            .map(|_| place(&paths, &snapshot, &Want::Auto).placement.machine().map(str::to_owned))
            .collect();
        assert_eq!(
            picks,
            vec![
                Some("a".to_owned()),
                Some("b".to_owned()),
                Some("a".to_owned()),
                Some("b".to_owned()),
                // Both hosts now have two agents starting, their limit.
                None,
            ]
        );
    }

    #[test]
    fn work_only_a_host_can_do_waits_for_room_there_however_free_this_mac_is() {
        let (_dir, paths) = scratch_paths();
        let mut snapshot = busy_here_two_hosts();
        snapshot.local = Some(load(0.0, 8, 0));
        snapshot.hosts[0].load = None;
        let picks: Vec<Option<String>> = (0..3)
            .map(|_| place_on_host(&paths, &snapshot))
            .map(|placed| Some(placed?.placement.machine()?.to_owned()))
            .collect();
        // "a" did not answer; "b" has room for two.
        assert_eq!(picks, vec![Some("b".to_owned()), Some("b".to_owned()), None]);
        assert_eq!(load_ledger(&paths).entries.len(), 2, "a refusal reserves nothing");
    }

    #[test]
    fn a_reservation_ends_when_an_agent_opens_in_its_worktree_or_it_is_let_go() {
        let (_dir, paths) = scratch_paths();
        let mut snapshot = busy_here_two_hosts();
        let first = place(&paths, &snapshot, &Want::Auto);
        assert_eq!(first.placement.machine(), Some("a"));
        attach(&paths, first.reservation.as_deref().unwrap(), "ssh://a/home/me/wt");
        let second = place(&paths, &snapshot, &Want::Auto);
        assert_eq!(second.placement.machine(), Some("b"));
        release(&paths, second.reservation.as_deref().unwrap());
        let third = place(&paths, &snapshot, &Want::Auto);
        attach(&paths, third.reservation.as_deref().unwrap(), "ssh://b/home/me/wt");
        release_worktree(&paths, "ssh://b/home/me/wt");
        assert_eq!(load_ledger(&paths).entries.len(), 1, "the first is still held");

        // An agent opened on "a": it is counted as one, and the reservation
        // no longer is as well.
        snapshot.hosts[0].load.as_mut().unwrap().working_agents = 1;
        snapshot.hosts[0].load.as_mut().unwrap().live_agents = 1;
        snapshot.occupied.insert("ssh://a/home/me/wt".to_owned());
        let counted = counted(&paths, &snapshot);
        assert_eq!(counted.hosts[0].load.unwrap().committed_working(), 1);
        assert_eq!(counted.hosts[1].load.unwrap().starting, 0);
        assert_eq!(place(&paths, &snapshot, &Want::Auto).placement.machine(), Some("b"));
    }

    /// Another process can hold the lock for longer than letting go waits for it.
    #[test]
    fn a_reservation_is_let_go_once_the_lock_is_free() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let reserve = |worktree: &str| {
            let placed = place(&paths, &Snapshot::default(), &Want::Host("a".into()));
            let id = placed.reservation.unwrap();
            attach(&paths, &id, worktree);
            id
        };
        let left = || load_ledger(&paths).entries.into_iter().map(|e| e.id).collect::<Vec<_>>();
        let by_id = reserve("ssh://a/one");
        let by_worktree = reserve("ssh://a/two");
        let kept = reserve("ssh://a/three");
        // For a worktree that is made where the second one was, once that is gone.
        let again = place(&paths, &Snapshot::default(), &Want::Host("a".into()));
        let again = again.reservation.unwrap();
        // The clock was set back since the first was made.
        let mut ledger = load_ledger(&paths);
        ledger.entries[0].at_ms += 60_000;
        save_ledger(&paths, &ledger).unwrap();

        let lock = crate::fan_out::acquire_private_lock(&paths, RESERVATIONS_LOCK).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| release(&paths, &by_id));
            scope.spawn(|| release_worktree(&paths, "ssh://a/two"));
        });
        let all = [by_id, by_worktree, kept.clone(), again.clone()];
        assert_eq!(left(), all, "both gave up waiting");

        let mut ledger = load_ledger(&paths);
        ledger.entries[3].worktree = Some("ssh://a/two".into());
        save_ledger(&paths, &ledger).unwrap();
        drop(lock);

        let deadline = Instant::now() + Duration::from_secs(20);
        while left() != [kept.as_str(), again.as_str()] {
            assert!(Instant::now() < deadline, "left: {:?}", left());
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_reservation_runs_out() {
        let (_dir, paths) = scratch_paths();
        let snapshot = busy_here_two_hosts();
        let mut ledger = Ledger::default();
        ledger.entries.push(Reservation {
            id: "old".into(),
            machine: Some("a".into()),
            worktree: None,
            at_ms: crate::time::now_ms() - RESERVATION_TTL_MS - 1,
        });
        save_ledger(&paths, &ledger).unwrap();
        assert_eq!(counted(&paths, &snapshot).hosts[0].load.unwrap().starting, 0);
    }

    #[test]
    fn a_named_place_is_reserved_too() {
        let (_dir, paths) = scratch_paths();
        let snapshot = busy_here_two_hosts();
        let placed = place(&paths, &snapshot, &Want::Host("b".into()));
        assert_eq!(placed.placement, Placement::Host { machine: "b".into(), because: None });
        let here = place(&paths, &snapshot, &Want::Here);
        assert_eq!(here.placement, Placement::Here { busy: None });
        let counted = counted(&paths, &snapshot);
        assert_eq!(counted.hosts[1].load.unwrap().starting, 1);
        assert_eq!(counted.local.unwrap().starting, 1);
    }

    #[test]
    fn place_here_if_free_counts_its_own_reservations_and_stops_when_busy() {
        let (_dir, paths) = scratch_paths();
        let snapshot = Snapshot {
            local: Some(load(0.0, 8, 0)),
            local_limits: Some(limits(1.0, 2)),
            hosts: Vec::new(),
            occupied: HashSet::new(),
        };
        let first = place_here_if_free(&paths, &snapshot).expect("first fits");
        assert_eq!(first.placement, Placement::Here { busy: None });
        let second = place_here_if_free(&paths, &snapshot).expect("second fits");
        assert_eq!(second.placement, Placement::Here { busy: None });
        assert_eq!(place_here_if_free(&paths, &snapshot), None);
        assert_eq!(load_ledger(&paths).entries.len(), 2, "a refusal reserves nothing");
    }

    #[test]
    fn a_windows_host_with_nothing_to_spare_is_busy() {
        // What Git for Windows' own tools say, a second apart: user, nice,
        // system and idle time.
        let load = |first: &str, second: &str| {
            let script = format!(
                "uname() {{ echo MINGW64_NT-10.0-26100; }}; sleep() {{ :; }}
                head() {{ if [ -z \"$asked\" ]; then asked=1; echo '{first}'; else echo '{second}'; fi; }}
                NUMBER_OF_PROCESSORS=4\n{LOAD_SCRIPT}"
            );
            let ran = std::process::Command::new("/bin/sh").arg("-c").arg(script).output().unwrap();
            parse_load(&String::from_utf8(ran.stdout).unwrap())
        };
        let limits = PlacementConfig::default().limits();
        let half = load("cpu  100 0 50 1000", "cpu  250 0 100 1200").unwrap();
        assert_eq!((half.load, half.cores), (2.0, 4));
        assert_eq!(half.busy_reason(&limits), None);
        let full = load("cpu  100 0 50 1000", "cpu  450 0 100 1001").unwrap();
        assert_eq!(full.busy_reason(&limits).as_deref(), Some("load 5.0 on 4 cores"));
        assert_eq!(load("cpu  1 0 1 1", "cpu  1 0 1 1"), None, "nothing was measured");
    }
}
