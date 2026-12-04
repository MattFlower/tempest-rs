//! Where a new worktree goes when this Mac is busy.
//!
//! A machine is busy when its load for each core, or the number of agents
//! working on it, is over a limit the user sets. A new worktree then goes
//! to the least loaded host that takes work and is not itself busy; with
//! none, it stays here. Nothing is sent anywhere unless the user has said
//! a host takes work (`hosts.json`, `takesWork`).

use serde::{Deserialize, Serialize};

/// The limits, in `config.json` under `placement`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PlacementConfig {
    /// The one-minute load average for each core above which a machine is
    /// busy. [`DEFAULT_MAX_LOAD_PER_CORE`] when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_load_per_core: Option<f64>,
    /// The number of agents working on a machine at which it is busy.
    /// [`DEFAULT_MAX_WORKING_AGENTS`] when absent; 0 for no such limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_working_agents: Option<u32>,
}

pub const DEFAULT_MAX_LOAD_PER_CORE: f64 = 1.0;
pub const DEFAULT_MAX_WORKING_AGENTS: u32 = 6;

/// The limits in force.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limits {
    pub max_load_per_core: f64,
    /// None for no limit.
    pub max_working_agents: Option<u32>,
}

impl PlacementConfig {
    pub fn limits(&self) -> Limits {
        let load = self
            .max_load_per_core
            .filter(|load| load.is_finite() && *load > 0.0)
            .unwrap_or(DEFAULT_MAX_LOAD_PER_CORE);
        let agents = match self.max_working_agents {
            Some(0) => None,
            Some(agents) => Some(agents),
            None => Some(DEFAULT_MAX_WORKING_AGENTS),
        };
        Limits { max_load_per_core: load.clamp(0.1, 64.0), max_working_agents: agents }
    }
}

/// How hard a machine is working.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MachineLoad {
    /// The one-minute load average.
    pub load: f64,
    pub cores: u32,
    /// Agents of this Tempest working there now.
    pub working_agents: u32,
}

impl MachineLoad {
    pub fn per_core(&self) -> f64 {
        self.load / f64::from(self.cores.max(1))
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
        match limits.max_working_agents {
            Some(most) if self.working_agents >= most => Some(format!(
                "{} {} working",
                self.working_agents,
                if self.working_agents == 1 { "agent" } else { "agents" }
            )),
            _ => None,
        }
    }
}

/// This Mac's load. None where the system will not say.
pub fn local_load(working_agents: u32) -> Option<MachineLoad> {
    let mut averages = [0f64; 3];
    // SAFETY: the pointer is to three doubles, and three are asked for.
    let filled = unsafe { libc::getloadavg(averages.as_mut_ptr(), 3) };
    if filled < 1 {
        return None;
    }
    let cores = std::thread::available_parallelism().map_or(1, |cores| cores.get() as u32);
    Some(MachineLoad { load: averages[0], cores, working_agents })
}

/// Prints a machine's `uptime` line and, on a line of its own, how many
/// cores it has. POSIX `sh`; works on Linux and macOS.
pub const LOAD_SCRIPT: &str = "\
LC_ALL=C uptime
getconf _NPROCESSORS_ONLN 2>/dev/null || getconf NPROCESSORS_ONLN 2>/dev/null || echo 1";

/// Read what [`LOAD_SCRIPT`] printed.
pub fn parse_load(text: &str, working_agents: u32) -> Option<MachineLoad> {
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
        working_agents,
    })
}

/// A host that could take a new worktree.
#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub machine: String,
    /// None when it could not be asked.
    pub load: Option<MachineLoad>,
}

/// Where a new worktree should be made.
#[derive(Clone, Debug, PartialEq)]
pub enum Placement {
    /// On this Mac. `busy` says why it would rather not have been, when
    /// it is busy and no host could take the work.
    Here { busy: Option<String> },
    /// On a host, because this Mac is busy.
    Host { machine: String, because: String },
}

/// Choose. `candidates` are the connected hosts that take work.
pub fn choose(local: Option<MachineLoad>, candidates: &[Candidate], limits: &Limits) -> Placement {
    let Some(because) = local.and_then(|load| load.busy_reason(limits)) else {
        return Placement::Here { busy: None };
    };
    let free = candidates
        .iter()
        .filter_map(|candidate| Some((candidate, candidate.load?)))
        .filter(|(_, load)| load.busy_reason(limits).is_none())
        .min_by(|(_, a), (_, b)| {
            a.per_core().total_cmp(&b.per_core()).then(a.working_agents.cmp(&b.working_agents))
        });
    match free {
        Some((candidate, _)) => Placement::Host { machine: candidate.machine.clone(), because },
        None => Placement::Here { busy: Some(because) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(load: f64, cores: u32, working_agents: u32) -> MachineLoad {
        MachineLoad { load, cores, working_agents }
    }

    fn host(machine: &str, at: Option<MachineLoad>) -> Candidate {
        Candidate { machine: machine.to_owned(), load: at }
    }

    #[test]
    fn limits_have_defaults_and_refuse_nonsense() {
        let limits = PlacementConfig::default().limits();
        assert_eq!(limits.max_load_per_core, DEFAULT_MAX_LOAD_PER_CORE);
        assert_eq!(limits.max_working_agents, Some(DEFAULT_MAX_WORKING_AGENTS));
        let set = PlacementConfig { max_load_per_core: Some(2.5), max_working_agents: Some(0) };
        assert_eq!(set.limits(), Limits { max_load_per_core: 2.5, max_working_agents: None });
        let bad = PlacementConfig { max_load_per_core: Some(f64::NAN), max_working_agents: None };
        assert_eq!(bad.limits().max_load_per_core, DEFAULT_MAX_LOAD_PER_CORE);
        // What is not set is not written.
        assert_eq!(serde_json::to_string(&PlacementConfig::default()).unwrap(), "{}");
    }

    #[test]
    fn a_machine_is_busy_by_its_load_for_each_core_or_its_working_agents() {
        let limits = Limits { max_load_per_core: 1.0, max_working_agents: Some(4) };
        assert_eq!(load(7.9, 8, 0).busy_reason(&limits), None);
        assert_eq!(load(12.34, 8, 0).busy_reason(&limits).as_deref(), Some("load 12.3 on 8 cores"));
        assert_eq!(load(0.5, 8, 4).busy_reason(&limits).as_deref(), Some("4 agents working"));
        let no_agent_limit = Limits { max_load_per_core: 1.0, max_working_agents: None };
        assert_eq!(load(0.5, 8, 40).busy_reason(&no_agent_limit), None);
    }

    #[test]
    fn uptime_is_read_on_linux_and_macos() {
        let linux = " 10:14:02 up 12 days,  3:01,  2 users,  load average: 0.52, 0.58, 0.59\n16\n";
        assert_eq!(parse_load(linux, 2), Some(load(0.52, 16, 2)));
        let mac = "10:14  up 3 days, 12:01, 4 users, load averages: 11.90 2.05 2.11\n10\n";
        assert_eq!(parse_load(mac, 0), Some(load(11.9, 10, 0)));
        // No core count: one is assumed, which errs towards busy.
        assert_eq!(
            parse_load("up 1 day, load average: 3.00, 1.00, 1.00\n", 0),
            Some(load(3.0, 1, 0))
        );
        assert_eq!(parse_load("no such thing\n4\n", 0), None);
        assert_eq!(parse_load("", 0), None);
    }

    #[test]
    fn this_mac_reports_a_load() {
        let here = local_load(3).expect("getloadavg answers on macOS and Linux");
        assert!(here.load >= 0.0 && here.cores >= 1);
        assert_eq!(here.working_agents, 3);
    }

    #[test]
    fn work_stays_here_until_this_mac_is_busy_then_goes_to_the_least_loaded_free_host() {
        let limits = Limits { max_load_per_core: 1.0, max_working_agents: Some(4) };
        let hosts = [
            host("big", Some(load(8.0, 32, 1))),
            host("small", Some(load(0.2, 2, 0))),
            host("swamped", Some(load(40.0, 8, 0))),
            host("silent", None),
        ];
        // Not busy: here, whatever the hosts are doing.
        assert_eq!(choose(Some(load(2.0, 8, 1)), &hosts, &limits), Placement::Here { busy: None });
        // Unknown: here.
        assert_eq!(choose(None, &hosts, &limits), Placement::Here { busy: None });
        // Busy: the host with the least load for each core.
        assert_eq!(
            choose(Some(load(20.0, 8, 1)), &hosts, &limits),
            Placement::Host { machine: "small".into(), because: "load 20.0 on 8 cores".into() }
        );
        // Busy, and every host is busy or cannot be asked: here, saying so.
        assert_eq!(
            choose(Some(load(1.0, 8, 5)), &hosts[2..], &limits),
            Placement::Here { busy: Some("5 agents working".into()) }
        );
        assert_eq!(
            choose(Some(load(20.0, 8, 0)), &[], &limits),
            Placement::Here { busy: Some("load 20.0 on 8 cores".into()) }
        );
    }
}
