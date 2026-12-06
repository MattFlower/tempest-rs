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
use tempest_core::config::Paths;
use tempest_core::host_worktrees::{HostRunner, QUICK, RunOutput};
use tempest_core::hosts::{self, HostFolders};
use tempest_core::placement::{
    self, Candidate, MachineLoad, Placed, Placement, PlacementConfig, Snapshot, Want,
};
use tempest_hc::{HcClient, HcTerminal, labels};

/// Runs programs on a machine through herdr-core.
pub struct HcRunner {
    pub client: HcClient,
    pub machine: String,
}

impl HostRunner for HcRunner {
    fn run(&self, argv: &[&str], cwd: Option<&str>, within: Duration) -> Result<RunOutput, String> {
        let out = self
            .client
            .exec_argv(Some(&self.machine), argv, cwd, &BTreeMap::new(), None, within)
            .map_err(|error| format!("{}: {error}", self.machine))?;
        Ok(RunOutput {
            code: if out.timed_out { None } else { out.code },
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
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

/// The hosts that could take a new worktree: connected, and set to take
/// work, and accepted by `eligible`.
pub fn candidate_hosts(
    client: &HcClient,
    host_folders: &HostFolders,
    eligible: &dyn Fn(&str) -> bool,
) -> Vec<String> {
    client
        .machines()
        .unwrap_or_default()
        .into_iter()
        .filter(|machine| machine.is_connected())
        .map(|machine| machine.name)
        .filter(|machine| host_folders.takes_work(machine) && eligible(machine))
        .collect()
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
    let ours = BTreeMap::from([(labels::OWNER.to_owned(), "1".to_owned())]);
    let terminals = client.list(&ours).unwrap_or_default();
    let (counts, occupied) = count_agents(&terminals);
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
/// hosts only when this Mac turns out to be busy. `eligible` says which
/// hosts could make this worktree at all (they keep a clone of its
/// repository). Blocks: keep it off the main thread.
pub fn place_new_worktree(
    client: &HcClient,
    paths: &Paths,
    config: &PlacementConfig,
    host_folders: &HostFolders,
    want: &Want,
    eligible: &dyn Fn(&str) -> bool,
) -> Placed {
    if *want != Want::Auto {
        return placement::place(paths, &Snapshot::default(), want);
    }
    let here = snapshot(client, config, host_folders, &[]);
    let busy = matches!(placement::preview(paths, &here), Placement::Here { busy: Some(_) });
    let measured = if busy {
        let hosts = candidate_hosts(client, host_folders, eligible);
        snapshot(client, config, host_folders, &hosts)
    } else {
        here
    };
    placement::place(paths, &measured, want)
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
}
