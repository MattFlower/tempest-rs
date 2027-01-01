//! Repositories on other machines, and where a new worktree goes.
//!
//! A folder on a host that is a Git repository is kept as one
//! (`tempest_core::hosts::HostRepo`): its worktrees, as that machine's git
//! lists them, are folders of the sidebar, made and removed there by git
//! (`tempest_core::host_worktrees`). A repository there that is the same
//! project as one here (their remotes agree) has its worktrees listed
//! under the local repository, beside the local ones.
//!
//! A new worktree of a local repository can be made on a host instead:
//! by choice, or because this Mac is busy (`tempest_core::placement`) and
//! a host that takes work has room.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::InputState;
use gpui_kit::component::{Disableable, Icon, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, Entity, SharedString, Window, div, px};
use tempest_control::placement::ReservationGuard;
use tempest_core::config::{AutomaticHosts, AutomaticHostsMode, Paths, RepoSettings};
use tempest_core::host_worktrees::{
    self, Cloned, FoundAt, HostRemoval, HostRunner, RemoteId, RepoProbe, RunOutput,
    StartHostWorktree, StartedHostWorktree,
};
use tempest_core::hosts::{self, HostFolder, HostListing, HostRepo, SyncedWorktrees};
use tempest_core::issue::LinkedIssue;
use tempest_core::placement::{
    self, BusyHere, Candidate, MachineLoad, Placed, Placement, Snapshot, Want,
};
use tempest_core::types::VcsType;
use tempest_core::vcs::{BranchAt, SubmoduleWork, Tool};
use tempest_core::worktree::{SourceRepo, StartOnHost, read_origin_url};
use tempest_hc::HcTerminal;
use tempest_term::hosted::SessionHost;

use super::AppView;
use super::agent_forwards::AgentForwardStatus;
use super::core::AppCore;
use super::dialogs::{Dialog, DialogState, NewWorktreeMode};
use super::linear_auto::LaunchesOnRecord;
use super::ticket_hosts::{forget_links, place_to_clone, usable_clone};
use crate::{host_fs, theme};

/// Runs a program on a machine through herdr-core.
#[derive(Clone)]
pub(super) struct HcRunner {
    pub host: SessionHost,
    pub machine: String,
}

impl HostRunner for HcRunner {
    fn run(&self, argv: &[&str], cwd: Option<&str>, within: Duration) -> Result<RunOutput, String> {
        let out = self
            .host
            .client()
            .exec_argv(
                Some(&self.machine),
                argv,
                cwd,
                &host_fs::agent_env(&self.machine),
                None,
                within,
            )
            // It can name the folder, whose path can have an address in it.
            .map_err(|error| {
                host_worktrees::without_secrets(&host_fs::hc_error(&self.machine, error))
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

/// Runs programs on one machine only: the one a name led to when it was
/// bound, by its target and its core's id. Each program is run only after
/// the name is found to lead there still, so that an address or saved path
/// sent to it does not go to another machine that has taken the name
/// meanwhile.
pub(super) struct BoundHcRunner {
    pub runner: HcRunner,
    /// How the machine is reached.
    pub target: String,
    /// Its core's own id.
    pub id: String,
    /// Set once [`Self::verify`] sees that the name no longer leads to this
    /// machine, so multi-command loops can stop without further checks.
    lost: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Clone for BoundHcRunner {
    fn clone(&self) -> Self {
        Self {
            runner: self.runner.clone(),
            target: self.target.clone(),
            id: self.id.clone(),
            lost: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }
}

impl BoundHcRunner {
    /// Bind to the machine `runner`'s name leads to in `machines`. `Err` when
    /// that does not say which one it is.
    pub fn new(runner: HcRunner, machines: &[tempest_hc::Machine]) -> Result<Self, String> {
        let known = machines
            .iter()
            .find(|known| known.name == runner.machine)
            .ok_or_else(|| format!("{} is no longer one of the hosts.", runner.machine))?;
        // Two that did not say are not known to be the same.
        if known.id.is_empty() {
            return Err(format!(
                "herdr-core did not say which machine {} is, so nothing was sent to it.",
                runner.machine
            ));
        }
        Ok(Self {
            target: known.target.clone(),
            id: known.id.clone(),
            runner,
            lost: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        })
    }

    /// Bind to the machine `runner`'s name leads to in `machines`, refusing
    /// when `folders` still keeps folders or repositories saved for another
    /// machine that used to have that name.
    pub fn for_host(
        runner: HcRunner,
        machines: &[tempest_hc::Machine],
        folders: &hosts::HostFolders,
    ) -> Result<Self, String> {
        if let Some(known) = machines.iter().find(|known| known.name == runner.machine)
            && folders.is_another_machine(&runner.machine, &known.target, &known.id)
        {
            return Err(format!(
                "{} is now the name of another machine, so nothing was sent to it. Remove its old folders from the sidebar first.",
                runner.machine
            ));
        }
        Self::new(runner, machines)
    }

    /// Whether [`Self::verify`] has already seen that the name no longer leads
    /// to the machine this runner was bound to.
    pub fn is_lost(&self) -> bool {
        self.lost.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Whether the name still leads to the machine it was bound to.
    pub fn verify(&self) -> Result<(), String> {
        let machine = &self.runner.machine;
        if self.id.is_empty() {
            self.lost.store(true, std::sync::atomic::Ordering::Relaxed);
            return Err(format!(
                "herdr-core did not say which machine {machine} is, so nothing was sent to it."
            ));
        }
        let machines = self
            .runner
            .host
            .client()
            .machines()
            .map_err(|error| host_fs::hc_error(machine, error))?;
        let known = machines.iter().find(|known| known.name == *machine);
        match known {
            Some(known) if known.target == self.target && known.id == self.id => Ok(()),
            Some(_) => {
                self.lost.store(true, std::sync::atomic::Ordering::Relaxed);
                Err(format!(
                    "{machine} is now the name of another machine, so nothing was sent to it. Try again if it is the one you mean."
                ))
            }
            None => {
                self.lost.store(true, std::sync::atomic::Ordering::Relaxed);
                Err(format!("{machine} is no longer one of the hosts."))
            }
        }
    }
}

impl HostRunner for BoundHcRunner {
    fn run(&self, argv: &[&str], cwd: Option<&str>, within: Duration) -> Result<RunOutput, String> {
        self.verify()?;
        self.runner.run(argv, cwd, within)
    }
}

/// A worktree on a host that is being deleted, with what was known of it here
/// when that began.
struct HostDeletion {
    folder: HostFolder,
    /// The main checkout of its repository there.
    repo: String,
    path: String,
    /// The path git has for it, which is the one that is deleted.
    by_git: String,
    /// The issue it was for, and the repository here whose it was.
    linked: Option<LinkedIssue>,
    local_repo: Option<String>,
    settings: RepoSettings,
    trackers: tempest_linear::Providers,
    paths: Paths,
    asked_at: Instant,
}

/// How that went.
struct HostDeleted {
    /// As [`host_worktrees::remove_worktree`] says.
    removed: Result<Option<String>, String>,
    /// What its repository has now.
    listed: Result<HostListing, String>,
    /// It was not deleted, but is gone together with its repository.
    is_gone: bool,
    unlinked_at: Instant,
    ticket_warning: Option<String>,
    /// A ticket moved to Done.
    done_ticket: Option<LinkedIssue>,
}

impl HostDeletion {
    /// Delete it there, and see to its issue here. Not on the main thread.
    fn run(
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

impl AppCore {
    /// What there is to know here of a worktree on a host that is to be deleted.
    fn host_deletion(&self, folder: HostFolder, repo: String, by_git: String) -> HostDeletion {
        let path = folder.worktree_path();
        let local_repo = self
            .host_folders
            .repo_at(&folder.machine, &repo)
            .and_then(|repo| repo.local_repo.clone());
        let settings = local_repo.as_ref().and_then(|local| self.repo_settings.get(local)).cloned();
        HostDeletion {
            linked: self.issue_links.get(&path).cloned(),
            local_repo,
            settings: settings.unwrap_or_default(),
            trackers: self.trackers.clone(),
            paths: self.paths.clone(),
            asked_at: Instant::now(),
            folder,
            repo,
            path,
            by_git,
        }
    }

    /// Delete a worktree on a host for an agent in it that asked for that
    /// ([`AppCore::archive_asked`]), with `there`, its terminals. Its branch is
    /// kept. As one here it gets its tabs back if it is kept after all, as when
    /// something would be lost that `removal` does not allow for.
    pub(super) fn archive_host_worktree(
        &mut self,
        folder: HostFolder,
        runner: BoundHcRunner,
        by_git: String,
        removal: HostRemoval,
        there: Vec<HcTerminal>,
        cx: &mut Context<Self>,
    ) {
        let Some(repo) = folder.repo.clone() else {
            return;
        };
        // Before its tabs go, and what is known of its issue with them.
        let deletion = self.host_deletion(folder, repo, by_git);
        self.set_worktree_aside(&deletion.path, cx);
        cx.spawn(async move |this, cx| {
            let (deletion, deleted) = cx
                .background_executor()
                .spawn(async move {
                    // Also those without a tab, before it is looked at once more.
                    for terminal in &there {
                        let _ = runner.runner.host.end(terminal);
                    }
                    let deleted = deletion.run(&runner, removal, None);
                    (deletion, deleted)
                })
                .await;
            let Ok(windows) = this.update(cx, |this, _| {
                let first = this.active_or_first_window().map(|window| window.id.clone());
                let mut windows: Vec<_> = this.windows.iter().collect();
                windows.sort_by_key(|window| Some(&window.id) != first.as_ref());
                windows.iter().map(|it| (it.handle, it.view.clone())).collect::<Vec<_>>()
            }) else {
                return;
            };
            // Any window can show it. One can have been closed just now.
            let mut ended = Some((deletion, deleted));
            for (handle, view) in windows {
                let _ = handle.update(cx, |_, window, cx| {
                    view.update(cx, |app, cx| {
                        if let Some((deletion, deleted)) = ended.take() {
                            app.host_worktree_archived(deletion, deleted, window, cx);
                        }
                    })
                });
            }
        })
        .detach();
        cx.notify();
    }
}

/// Where the New Worktree dialog is to make the worktree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Place {
    /// Here, unless this Mac is busy and a host that takes work has room.
    Auto,
    Here,
    Host(String),
}

/// The choice, and what it is made on.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct PlaceState {
    pub place: Place,
    /// The repository here that the worktree is to be of, whose settings say
    /// which hosts Automatic may use.
    pub repo_path: String,
    /// The hosts there is a line to, and, once measured, that could have the
    /// repository.
    pub hosts: Vec<String>,
    /// What the repository is kept with here. On a host it is Git.
    pub vcs: VcsType,
    /// There is no remote to clone the repository from, and no host has it.
    pub no_remote: bool,
    /// This Mac and those hosts, once measured.
    pub measured: Option<Box<Measured>>,
    /// Where it was decided to go when the dialog was submitted, and the
    /// reservation that holds that machine's room meanwhile.
    pub decided: Option<Placed>,
}

/// This Mac and the hosts, as measured when the dialog opened.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Measured {
    /// Without the reservations on file. This is what a place is decided on:
    /// [`placement::place`] counts those there are by then.
    uncounted: Snapshot,
    /// With the reservations that were on file then, of other windows and
    /// `tempest` processes, counted. This is what the dialog shows.
    counted: Snapshot,
}

impl Measured {
    /// Reads the reservations on file: not for the main thread.
    fn new(paths: &Paths, uncounted: Snapshot) -> Self {
        let counted = placement::counted(paths, &uncounted);
        Self { uncounted, counted }
    }
}

impl Place {
    fn want(&self) -> Want {
        match self {
            Place::Auto => Want::Auto,
            Place::Here => Want::Here,
            Place::Host(machine) => Want::Host(machine.clone()),
        }
    }
}

/// A worktree to make on a host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct HostWorktreeRequest {
    pub machine: String,
    /// The repository's main checkout there, when it is one already kept.
    pub repo: Option<String>,
    /// The repository here that it is a worktree of, when there is one:
    /// where the remote and the prepare script come from.
    pub local_repo: Option<String>,
    pub name: String,
    pub branch: Option<String>,
    pub use_existing_branch: bool,
    /// The bookmark here that it starts from, when not the remote's default
    /// branch.
    pub start_from: Option<String>,
    /// Why it goes to the host rather than here, when Tempest chose.
    pub because: Option<String>,
    /// The placement's reservation, to be named the new worktree or let go.
    pub reservation: Option<String>,
}

/// The room held for a worktree while it is made, let go when this is dropped
/// unless the worktree was named. That waits for a lock, so another thread does
/// it.
pub(super) struct HeldRoom(Option<ReservationGuard>);

impl HeldRoom {
    pub fn new(paths: &Paths, reservation: Option<String>) -> HeldRoom {
        HeldRoom(reservation.map(|id| ReservationGuard::new(paths, Some(id))))
    }

    /// The worktree was made. Blocks: keep it off the main thread.
    pub fn attach(mut self, worktree: &str) {
        if let Some(reservation) = self.0.take() {
            reservation.attach(worktree);
        }
    }
}

impl Drop for HeldRoom {
    fn drop(&mut self) {
        if let Some(reservation) = self.0.take() {
            std::thread::spawn(move || drop(reservation));
        }
    }
}

/// What to add to a git error from `machine` that says it had no key the
/// server accepts.
pub(super) fn agent_hint(
    error: &str,
    machine: &str,
    via: bool,
    forwarding: bool,
    status: Option<&AgentForwardStatus>,
) -> Option<String> {
    if !error.contains("Permission denied (publickey)") {
        return None;
    }
    if via {
        // Reached through a command: there is no ssh to forward the agent over.
        return Some(format!(
            "git on {machine} has no SSH key it can use. Give it one there (a key without a passphrase, or one in an agent running there), or credentials for the server."
        ));
    }
    Some(match (forwarding, status) {
        (false, _) => format!(
            "git on {machine} has no SSH key it can use. To let it use this Mac's, turn on Forward SSH agent for {machine} in Settings → SSH Hosts."
        ),
        (true, Some(AgentForwardStatus::Failed(why))) => {
            format!("Your SSH agent is not forwarded to {machine}: {why}")
        }
        (true, Some(AgentForwardStatus::Active)) => {
            "Your SSH agent is forwarded there, but none of its keys was accepted: check that ssh-add -l on this Mac lists the key for this server.".to_owned()
        }
        (true, _) => format!(
            "Your SSH agent is still being forwarded to {machine}: try again in a moment."
        ),
    })
}

/// How often the hosts' own git is asked which worktrees there are.
pub(super) const SYNC_EVERY_TICKS: u32 = 10;

fn last_part(path: &str) -> String {
    path.rsplit('/').find(|part| !part.is_empty()).unwrap_or("/").to_owned()
}

/// Those of the repositories here that can have worktrees on hosts.
fn repos_for_hosts(repos: &[SourceRepo]) -> Vec<String> {
    let repos = repos.iter().filter(|repo| repo.can_have_host_worktrees());
    repos.map(|repo| repo.path.clone()).collect()
}

/// These repositories here, each with the address of its remote. One without is
/// left out.
fn origins_of(git: &Tool, repos: Vec<String>) -> Vec<(String, String)> {
    let with_origin = |path: String| {
        let origin = read_origin_url(git, &path).ok()??;
        Some((path, origin))
    };
    repos.into_iter().filter_map(with_origin).collect()
}

/// The repository here, of those in `origins`, to link a clone to that is kept
/// without a link and has `remote` on record. The clone is asked for the remote it
/// has `now`, as another project may have been put there since, but only where
/// what is on record leaves it possible: that goes to its machine.
fn repo_to_link<'a>(
    remote: &RemoteId,
    origins: &'a [(String, String)],
    now: impl FnOnce() -> Option<String>,
) -> Option<&'a str> {
    if !origins.iter().any(|(_, ours)| remote.may_be_of(ours)) {
        return None;
    }
    let now = now()?;
    let is_its = |(_, ours): &&(String, String)| {
        remote.may_be_of(ours) && host_worktrees::same_remote(ours, &now)
    };
    origins.iter().find(is_its).map(|(local, _)| local.as_str())
}

/// A repository found on a machine, to be kept. It is linked to the one here
/// that has its remote, going by `origins`: the paths and remotes of those here.
fn found_repo(machine: &str, there: &RepoProbe, origins: &[(String, String)]) -> HostRepo {
    let origin = there.origin.as_deref();
    let local = origin.and_then(|origin| {
        origins.iter().find(|(_, ours)| host_worktrees::same_remote(ours, origin))
    });
    HostRepo {
        machine: machine.to_owned(),
        path: there.main.clone(),
        name: last_part(&there.main),
        local_repo: local.map(|(path, _)| path.clone()),
        origin: origin.map(RemoteId::of_clone),
        managed: false,
    }
}

fn describe_load(load: &MachineLoad) -> String {
    format!(
        "load {:.1} on {} {}",
        load.load,
        load.cores,
        if load.cores == 1 { "core" } else { "cores" }
    )
}

/// What is known of the hosts in the dialog that the repository's settings allow
/// and that take new worktrees. One that connected after the dialog opened is not
/// among those.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Takers {
    /// At least one is connected.
    Connected,
    /// None is connected, or there are none.
    NotConnected,
    /// There are some, but herdr-core has stopped saying which are connected.
    Unknown,
}

/// What the dialog says under the choice of where. `allowed` is what the
/// repository's settings say of the hosts.
pub(super) fn place_hint(
    state: &PlaceState,
    chosen: &Placement,
    allowed: &AutomaticHosts,
    takers: Takers,
) -> String {
    if state.no_remote {
        return "This repository has no remote a host could clone it from, so it is made on this Mac."
            .to_owned();
    }
    let hint = place_of_choice(state, chosen, allowed, takers);
    let on_host = match &state.place {
        Place::Here => false,
        Place::Host(_) => true,
        Place::Auto => chosen.machine().is_some(),
    };
    if !on_host || state.vcs == VcsType::Git {
        return hint;
    }
    let hint = format!(
        "{hint} It is a plain Git worktree there: commits you have not pushed are not in it, and jj commands, such as in the prepare script, may fail."
    );
    match state.place {
        Place::Auto => {
            format!("{hint} One that starts from a bookmark you have not pushed is made here.")
        }
        _ => hint,
    }
}

fn place_of_choice(
    state: &PlaceState,
    chosen: &Placement,
    allowed: &AutomaticHosts,
    takers: Takers,
) -> String {
    match &state.place {
        Place::Here => "It is made on this Mac.".to_owned(),
        Place::Host(machine) => {
            let mut hint = format!(
                "It is made on {machine}, from the remote's default branch. The repository is cloned there first if it is not there yet."
            );
            if !allowed.allows(machine) {
                hint.push_str(
                    " Repository Settings keep Automatic from using it for this repository.",
                );
            }
            hint
        }
        Place::Auto => match chosen {
            Placement::Host { machine, because: Some(because) } => {
                format!("This Mac is busy ({because}), so it is made on {machine}.")
            }
            Placement::Host { machine, because: None } => format!("It is made on {machine}."),
            Placement::Here { busy: Some(busy @ BusyHere { because, .. }) } => {
                match (allowed.mode, takers) {
                    (AutomaticHostsMode::ThisMac, _) => format!(
                        "This Mac is busy ({because}), but Repository Settings keep this repository's work on this Mac: it is made here."
                    ),
                    (_, Takers::Unknown) => format!(
                        "This Mac is busy ({because}). herdr-core is not answering, so Tempest cannot tell which hosts are connected: it is made here."
                    ),
                    (AutomaticHostsMode::Selected, Takers::Connected) => format!(
                        "This Mac is busy ({because}), but no host selected for this repository {}: it is made here.",
                        busy.no_room()
                    ),
                    (AutomaticHostsMode::Selected, Takers::NotConnected) => format!(
                        "This Mac is busy ({because}). None of the hosts above is connected, selected in Repository Settings and set to take new worktrees (Settings → SSH Hosts), so it is made here."
                    ),
                    (AutomaticHostsMode::Any, Takers::Connected) => format!(
                        "This Mac is busy ({because}), but no host that takes new worktrees {}: it is made here.",
                        busy.no_room()
                    ),
                    (AutomaticHostsMode::Any, Takers::NotConnected) => format!(
                        "This Mac is busy ({because}). None of the hosts above is connected and takes new worktrees (Settings → SSH Hosts), so it is made here."
                    ),
                }
            }
            Placement::Here { busy: None } => {
                match state.measured.as_ref().and_then(|m| m.counted.local) {
                    Some(load) => {
                        format!("This Mac has room ({}): it is made here.", describe_load(&load))
                    }
                    // However busy this Mac turns out to be.
                    None if takers == Takers::Unknown => "herdr-core is not answering, so Tempest cannot tell which hosts are connected: it is made here.".to_owned(),
                    None if takers == Takers::NotConnected => {
                        "No host that Automatic may choose is connected: it is made here.".to_owned()
                    }
                    None => "It is made here unless this Mac is busy.".to_owned(),
                }
            }
        },
    }
}

/// The bookmark named in New Worktree: where the worktree starts, on a host
/// too, and not the branch it has out. It need not be in the dialog's list,
/// which may not have come yet and has those only a remote has as `name@remote`.
fn bookmark_to_start_from(
    repo: &SourceRepo,
    typed: &Entity<InputState>,
    cx: &App,
) -> Option<String> {
    let typed = typed.read(cx).value().trim().to_owned();
    (repo.vcs_type == VcsType::Jj && !typed.is_empty()).then_some(typed)
}

/// A host in Repository Settings, and why Tempest would not choose it now even
/// if it is selected.
#[derive(Clone, Debug, PartialEq, Eq)]
struct AutomaticHostRow {
    machine: String,
    note: Option<&'static str>,
}

/// The hosts to select from: those there are, then those selected that are not
/// among them, so that they can be cleared.
/// `verified` is whether `machines` is what herdr-core said last.
fn automatic_host_rows(
    machines: &[tempest_hc::Machine],
    verified: bool,
    folders: &hosts::HostFolders,
    allowed: &AutomaticHosts,
) -> Vec<AutomaticHostRow> {
    let known = machines.iter().map(|machine| AutomaticHostRow {
        machine: machine.name.clone(),
        note: if !folders.takes_work(&machine.name) {
            Some("does not take new worktrees (Settings → SSH Hosts)")
        } else if !machine.is_connected() {
            Some("not connected")
        } else {
            None
        },
    });
    // Until herdr-core has said which machines it has, none is known to be gone.
    let note = match verified {
        true => "no longer one of your SSH hosts",
        false => "not connected",
    };
    let is_known = |name: &String| machines.iter().any(|machine| machine.name == *name);
    // Once each, though a file changed by hand can name one twice.
    let lost: BTreeSet<&String> = allowed.hosts.iter().filter(|name| !is_known(name)).collect();
    let lost =
        lost.into_iter().map(|name| AutomaticHostRow { machine: name.clone(), note: Some(note) });
    known.chain(lost).collect()
}

impl AppView {
    /// Save the folders and repositories kept on hosts, and tell the windows.
    pub(super) fn host_folders_changed(&mut self, cx: &mut Context<Self>) {
        self.core.update(cx, |core, cx| {
            core.save_host_folders(cx);
            cx.notify();
        });
    }

    fn host_connected(&self, machine: &str, cx: &App) -> bool {
        self.core
            .read(cx)
            .machines
            .iter()
            .any(|known| known.name == machine && known.is_connected())
    }

    pub(super) fn connected_hosts(&self, cx: &App) -> Vec<String> {
        let core = self.core.read(cx);
        core.machines
            .iter()
            .filter(|machine| {
                machine.is_connected()
                    && !core.host_folders.is_another_machine(
                        &machine.name,
                        &machine.target,
                        &machine.id,
                    )
            })
            .map(|machine| machine.name.clone())
            .collect()
    }

    /// The choice of where a new worktree of `repo` goes, when there is
    /// one to make: a repository that can have worktrees on hosts, and a
    /// host there is a line to.
    pub(super) fn initial_place(&self, repo: &SourceRepo, cx: &App) -> Option<PlaceState> {
        let connected = self.connected_hosts(cx);
        if !repo.can_have_host_worktrees() || connected.is_empty() {
            return None;
        }
        Some(PlaceState {
            place: Place::Auto,
            repo_path: repo.path.clone(),
            hosts: connected,
            vcs: repo.vcs_type,
            no_remote: false,
            measured: None,
            decided: None,
        })
    }

    /// Whether Automatic may choose `machine` now: there is a line to it, going
    /// by what herdr-core said not long ago, it takes work, and the repository's
    /// settings allow it.
    fn may_take(&self, machine: &str, allowed: &AutomaticHosts, cx: &App) -> bool {
        let core = self.core.read(cx);
        core.knows_connections()
            && self.host_connected(machine, cx)
            && !core.host_is_another_machine(machine)
            && self.is_set_to_take(machine, allowed, cx)
    }

    fn is_set_to_take(&self, machine: &str, allowed: &AutomaticHosts, cx: &App) -> bool {
        self.core.read(cx).host_folders.takes_work(machine) && allowed.allows(machine)
    }

    /// What is known now of those of `hosts` that Automatic could choose.
    fn known_takers(&self, hosts: &[String], allowed: &AutomaticHosts, cx: &App) -> Takers {
        if hosts.iter().any(|machine| self.may_take(machine, allowed, cx)) {
            Takers::Connected
        } else if !self.core.read(cx).knows_connections()
            && hosts.iter().any(|machine| self.is_set_to_take(machine, allowed, cx))
        {
            Takers::Unknown
        } else {
            Takers::NotConnected
        }
    }

    /// The measurements of the hosts that Automatic may choose now for the
    /// repository at `repo_path`. They were taken when the dialog opened, and
    /// a host can have gone out of reach since.
    fn takers(&self, measured: &Snapshot, repo_path: &str, cx: &App) -> Snapshot {
        let allowed = self.core.read(cx).automatic_hosts(repo_path);
        let mut takers = measured.clone();
        takers.hosts.retain(|Candidate { machine, .. }| self.may_take(machine, &allowed, cx));
        takers
    }

    /// Whether what was decided for the repository at `repo_path` can be gone
    /// through with. Deciding takes a moment, in which the host that Automatic
    /// chose can have gone out of reach. One the user named stands regardless:
    /// that it cannot be used is theirs to hear.
    fn still_stands(&self, placement: &Placement, repo_path: &str, cx: &App) -> bool {
        match placement {
            // Only Automatic has a reason for its choice.
            Placement::Host { machine, because: Some(_) } => {
                self.may_take(machine, &self.core.read(cx).automatic_hosts(repo_path), cx)
            }
            Placement::Host { because: None, .. } | Placement::Here { .. } => true,
        }
    }

    /// What Automatic comes to with what is known now.
    pub(super) fn chosen_placement(&self, state: &PlaceState, cx: &App) -> Placement {
        let Some(measured) = &state.measured else {
            return Placement::Here { busy: None };
        };
        let takers = self.takers(&measured.counted, &state.repo_path, cx);
        let limits = takers.local_limits.unwrap_or_else(|| {
            self.core.read(cx).config.placement.clone().unwrap_or_default().limits()
        });
        placement::choose(takers.local, &limits, &takers.hosts)
    }

    /// Decide where the dialog's worktree goes, writing the placement
    /// down so that others made meanwhile count it, then submit again.
    /// Returns false when there is nothing to decide.
    pub(super) fn decide_place(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.decide_place_without(Vec::new(), None, window, cx)
    }

    /// [`Self::decide_place`] when Automatic chose the hosts in `lost` for this
    /// submission and could not have them. They are not chosen again, also when
    /// they are back, so that it is decided at last however hosts come and go.
    /// `reservation` is the one made for the last of them, to be let go first.
    fn decide_place_without(
        &mut self,
        mut lost: Vec<String>,
        reservation: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(DialogState {
            id,
            busy: false,
            dialog: Dialog::New { repo, branch, from, .. },
            ..
        }) = &self.dialog
        else {
            return false;
        };
        if from.mode != NewWorktreeMode::Blank {
            return false;
        }
        let Some(state) = &from.place else {
            return false;
        };
        if state.decided.is_some() {
            return false;
        }
        let dialog_id = *id;
        let want = state.place.want();
        let bookmark =
            bookmark_to_start_from(repo, branch, cx).filter(|_| state.place == Place::Auto);
        let repo_path = repo.path.clone();
        let decided_for = repo_path.clone();
        let tools = self.core.read(cx).pr_tools();
        let mut snapshot = match &state.measured {
            Some(measured) => self.takers(&measured.uncounted, &state.repo_path, cx),
            None => Snapshot::default(),
        };
        snapshot.hosts.retain(|host| !lost.contains(&host.machine));
        let paths = self.core.read(cx).paths.clone();
        if let Some(state) = &mut self.dialog {
            state.busy = true;
            state.error = None;
        }
        cx.notify();
        let ledger = paths.clone();
        cx.spawn_in(window, async move |this, cx| {
            let placed = cx
                .background_executor()
                .spawn(async move {
                    if let Some(reservation) = reservation {
                        placement::release(&paths, &reservation);
                    }
                    // No host could start from one that was not pushed.
                    if let Some(bookmark) = bookmark
                        && !StartOnHost::of_bookmark(&tools, &repo_path, &bookmark).is_pushed
                    {
                        snapshot.hosts.clear();
                    }
                    placement::place(&paths, &snapshot, &want)
                })
                .await;
            let reservation = placed.reservation.clone();
            let is_wanted = this.update_in(cx, |this, window, cx| {
                let still_stands = this.still_stands(&placed.placement, &decided_for, cx);
                let Some(DialogState { id, busy, dialog: Dialog::New { from, .. }, .. }) =
                    &mut this.dialog
                else {
                    return false;
                };
                if *id != dialog_id {
                    return false;
                }
                *busy = false;
                if !still_stands {
                    // Nothing was started there.
                    lost.extend(placed.placement.machine().map(str::to_owned));
                    this.decide_place_without(lost, placed.reservation, window, cx);
                    return true;
                }
                if let Some(state) = &mut from.place {
                    state.decided = Some(placed);
                }
                this.submit_dialog(window, cx);
                true
            });
            // The dialog was closed meanwhile, or its window was.
            if !is_wanted.unwrap_or(false)
                && let Some(reservation) = reservation
            {
                cx.background_executor()
                    .spawn(async move { placement::release(&ledger, &reservation) })
                    .await;
            }
        })
        .detach();
        true
    }

    /// The reservation the open dialog's placement holds, if any.
    pub(super) fn dialog_reservation(&self) -> Option<String> {
        let DialogState { dialog: Dialog::New { from, .. }, .. } = self.dialog.as_ref()? else {
            return None;
        };
        from.place.as_ref()?.decided.as_ref()?.reservation.clone()
    }

    /// Let the open dialog's reservation go after a failure, so that
    /// submitting again decides afresh.
    pub(super) fn forget_dialog_placement(&mut self, cx: &App) {
        let paths = self.core.read(cx).paths.clone();
        if let Some(DialogState { dialog: Dialog::New { from, .. }, .. }) = &mut self.dialog
            && let Some(state) = &mut from.place
            && let Some(decided) = state.decided.take()
            && let Some(reservation) = decided.reservation
        {
            std::thread::spawn(move || placement::release(&paths, &reservation));
        }
    }

    /// Measure this Mac and the hosts for the dialog that is open, leaving out
    /// the hosts that could not have the repository: it has no remote, and
    /// they keep no clone of it.
    pub(super) fn measure_place(&mut self, cx: &mut Context<Self>) {
        let Some(DialogState { id, dialog: Dialog::New { repo, from, .. }, .. }) = &self.dialog
        else {
            return;
        };
        let Some(state) = &from.place else {
            return;
        };
        let dialog_id = *id;
        let repo_path = repo.path.clone();
        let mut asked = state.hosts.clone();
        let core = self.core.read(cx);
        let Some(host) = core.host.clone() else {
            return;
        };
        let config = core.config.placement.clone().unwrap_or_default();
        let host_folders = core.host_folders.clone();
        let paths = core.paths.clone();
        let git = core.pr_tools().git;
        cx.spawn(async move |this, cx| {
            let (measured, able) = cx
                .background_executor()
                .spawn(async move {
                    // One that git could not tell of is not known to have none.
                    if read_origin_url(&git, &repo_path) == Ok(None) {
                        asked.retain(|machine| {
                            host_folders.repo_for(machine, &repo_path, None).is_some()
                        });
                    }
                    let measured = tempest_control::placement::snapshot(
                        host.client(),
                        &config,
                        &host_folders,
                        &asked,
                    );
                    (Box::new(Measured::new(&paths, measured)), asked)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(DialogState { id, dialog: Dialog::New { from, .. }, .. }) =
                    &mut this.dialog
                    && *id == dialog_id
                    && let Some(state) = &mut from.place
                {
                    state.measured = Some(measured);
                    if matches!(&state.place, Place::Host(machine) if !able.contains(machine)) {
                        state.place = Place::Auto;
                    }
                    state.no_remote = able.is_empty();
                    state.hosts = able;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn set_new_worktree_place(&mut self, place: Place, cx: &mut Context<Self>) {
        if let Some(DialogState { busy: false, dialog: Dialog::New { from, .. }, error, .. }) =
            &mut self.dialog
            && let Some(state) = &mut from.place
        {
            state.place = place;
            state.decided = None;
            *error = None;
            cx.notify();
        }
    }

    /// The row of the New Worktree dialog that says where.
    pub(super) fn render_place(
        &self,
        state: &PlaceState,
        busy: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let chip = |id: String, text: String, place: Place, cx: &mut Context<Self>| {
            let selected = state.place == place;
            let selector = id.clone();
            let button = Button::new(SharedString::from(id))
                .debug_selector(move || selector.clone())
                .xsmall()
                .disabled(busy)
                .label(text)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_new_worktree_place(place.clone(), cx);
                }));
            if selected { button.primary() } else { button.outline() }
        };
        let mut chips = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1p5()
            .child(chip("new-worktree-place-auto".into(), "Automatic".into(), Place::Auto, cx))
            .child(chip("new-worktree-place-here".into(), "This Mac".into(), Place::Here, cx));
        for machine in &state.hosts {
            chips = chips.child(chip(
                format!("new-worktree-place-{machine}"),
                machine.clone(),
                Place::Host(machine.clone()),
                cx,
            ));
        }
        let allowed = self.core.read(cx).automatic_hosts(&state.repo_path);
        let takers = self.known_takers(&state.hosts, &allowed, cx);
        let chosen = self.chosen_placement(state, cx);
        let hint = place_hint(state, &chosen, &allowed, takers);
        div()
            .flex()
            .flex_col()
            .gap_1p5()
            .child(div().text_size(px(11.)).text_color(theme::subtext()).child("Where"))
            .child(chips)
            .child(
                div()
                    .debug_selector(|| "new-worktree-place-hint".to_owned())
                    .text_size(px(11.))
                    .text_color(theme::overlay())
                    .child(hint),
            )
            .into_any_element()
    }

    /// The part of Repository Settings that says which hosts Tempest may choose
    /// by itself: for a repository that can have worktrees on hosts, whether or
    /// not there is a host yet, so that it can be kept on this Mac beforehand.
    pub(super) fn render_automatic_hosts(
        &self,
        repo: &SourceRepo,
        draft: &RepoSettings,
        busy: bool,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !repo.can_have_host_worktrees() {
            return None;
        }
        let core = self.core.read(cx);
        let allowed = draft.automatic_hosts.clone().unwrap_or_default();
        let rows = automatic_host_rows(
            &core.machines,
            core.machines_verified,
            &core.host_folders,
            &allowed,
        );
        let small = |text: String| {
            div().text_size(px(11.)).text_color(theme::overlay()).child(SharedString::from(text))
        };
        let mut modes = div().flex().flex_wrap().gap_1();
        for mode in AutomaticHostsMode::ALL {
            let id = format!("repo-automatic-hosts-{}", mode.label());
            let selector = id.clone();
            modes = modes.child(
                Button::new(SharedString::from(id))
                    .debug_selector(move || selector.clone())
                    .outline()
                    .xsmall()
                    .when(allowed.mode == mode, |button| button.primary())
                    .disabled(busy)
                    .label(mode.label())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.edit_automatic_hosts(|allowed| allowed.mode = mode, cx);
                    })),
            );
        }
        let hint = match allowed.mode {
            AutomaticHostsMode::Any => {
                "When this Mac is busy, or a ticket is for another system, Tempest can choose any host that takes new worktrees (Settings → SSH Hosts): for tickets it picks up, for Automatic in New Worktree and for fan-out runs."
            }
            AutomaticHostsMode::Selected => {
                "Tempest only chooses the hosts ticked here, and only while they take new worktrees (Settings → SSH Hosts). You can still choose another one yourself."
            }
            AutomaticHostsMode::ThisMac => {
                "Tempest chooses no host for this repository, however busy this Mac is, and does not pick up its tickets for other systems. You can still choose a host yourself."
            }
        };
        let mut section = div()
            .flex()
            .flex_col()
            .gap_1p5()
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(theme::subtext())
                    .child("SSH hosts Tempest may choose"),
            )
            .child(modes)
            .child(small(hint.to_owned()));
        if allowed.mode == AutomaticHostsMode::Selected {
            // Until herdr-core has said which there are, there may be some.
            let none_selected = match rows.is_empty() && core.machines_verified {
                true => "There is no SSH host to select, so Tempest keeps the work on this Mac.",
                false => "No host is selected, so Tempest keeps the work on this Mac.",
            };
            for AutomaticHostRow { machine, note } in rows {
                let id = format!("repo-automatic-host-{machine}");
                let selector = id.clone();
                let shown = machine.clone();
                section = section.child(
                    div()
                        .pl_2()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            Checkbox::new(SharedString::from(id))
                                .debug_selector(move || selector.clone())
                                .small()
                                .checked(allowed.is_selected(&machine))
                                .disabled(busy)
                                .label(shown)
                                .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                    let checked = *checked;
                                    this.edit_automatic_hosts(
                                        |allowed| allowed.select(&machine, checked),
                                        cx,
                                    );
                                })),
                        )
                        .children(note.map(|note| small(note.to_owned()))),
                );
            }
            if allowed.hosts.is_empty() {
                section = section.child(
                    div().text_size(px(11.)).text_color(theme::yellow()).child(none_selected),
                );
            }
        }
        Some(section.into_any_element())
    }

    /// Change which hosts Tempest may choose in the Repository Settings that
    /// are open.
    fn edit_automatic_hosts(
        &mut self,
        change: impl FnOnce(&mut AutomaticHosts),
        cx: &mut Context<Self>,
    ) {
        if let Some(DialogState {
            busy: false, dialog: Dialog::RepoSettings { draft, .. }, ..
        }) = &mut self.dialog
        {
            change(draft.automatic_hosts.get_or_insert_with(Default::default));
            cx.notify();
        }
    }

    /// What the open dialog asks to be made on a host, if that is what it
    /// asks: a new worktree of a repository there, or one of a repository
    /// here that is to go to a host. `Err` is what is wrong with it.
    pub(super) fn host_worktree_request(
        &self,
        cx: &App,
    ) -> Option<Result<HostWorktreeRequest, String>> {
        let state = self.dialog.as_ref()?;
        let (machine, repo, local_repo, name, branch, existing, start_from, because) =
            match &state.dialog {
                Dialog::NewHostWorktree { machine, repo, name, branch } => {
                    let branch = branch.read(cx).value().trim().to_owned();
                    (
                        machine.clone(),
                        Some(repo.clone()),
                        self.core
                            .read(cx)
                            .host_folders
                            .repo_at(machine, repo)
                            .and_then(|r| r.local_repo.clone()),
                        name.read(cx).value().trim().to_owned(),
                        branch.clone(),
                        // On a host the branch is one that exists whenever it
                        // is named: a new one takes the worktree's name.
                        !branch.is_empty(),
                        None,
                        None,
                    )
                }
                Dialog::New { repo, name, branch: branch_input, branches, from, .. }
                    if from.mode == NewWorktreeMode::Blank =>
                {
                    let place = from.place.as_ref()?;
                    let decided = match &place.decided {
                        Some(decided) => decided.placement.clone(),
                        None => match &place.place {
                            Place::Here => return None,
                            Place::Host(machine) => {
                                Placement::Host { machine: machine.clone(), because: None }
                            }
                            Place::Auto => self.chosen_placement(place, cx),
                        },
                    };
                    let (machine, because) = match decided {
                        Placement::Host { machine, because } => (machine, because),
                        Placement::Here { .. } => return None,
                    };
                    let branch = branch_input.read(cx).value().trim().to_owned();
                    let existing = branches.iter().any(|option| option.name == branch);
                    let start_from = bookmark_to_start_from(repo, branch_input, cx);
                    let (branch, existing) = match start_from {
                        Some(_) => (String::new(), false),
                        None => (branch, existing),
                    };
                    (
                        machine,
                        None,
                        Some(repo.path.clone()),
                        name.read(cx).value().trim().to_owned(),
                        branch,
                        existing,
                        start_from,
                        because,
                    )
                }
                _ => return None,
            };
        if !tempest_core::worktree::is_valid_worktree_name(&name) {
            return Some(Err("Name contains invalid characters".to_owned()));
        }
        Some(Ok(HostWorktreeRequest {
            machine,
            repo,
            local_repo,
            name,
            branch: (!branch.is_empty()).then_some(branch),
            use_existing_branch: existing,
            start_from,
            because,
            reservation: self.dialog_reservation(),
        }))
    }

    /// Make the worktree the dialog asked for on a host: clone the
    /// repository there if it is not there, make the worktree, run the
    /// prepare script, and go to it.
    pub(super) fn start_host_worktree(
        &mut self,
        request: HostWorktreeRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(host) = self.core.read(cx).host.clone() else {
            return self.fail_dialog("herdr-core is not running", cx);
        };
        let machine = request.machine.clone();
        if !self.host_connected(&machine, cx) {
            return self.fail_dialog(format!("{machine} is out of reach"), cx);
        }
        // The machine the name leads to now: whatever is sent, and the
        // question about the address, are for that one only.
        let bound = {
            let core = self.core.read(cx);
            BoundHcRunner::for_host(
                HcRunner { host, machine: machine.clone() },
                &core.machines,
                &core.host_folders,
            )
        };
        let runner = match bound {
            Ok(runner) => runner,
            Err(error) => return self.fail_dialog(error, cx),
        };
        let bound_identity = (runner.target.clone(), runner.id.clone());
        if let Some(state) = &mut self.dialog {
            state.busy = true;
            state.error = None;
        }
        cx.notify();
        // The repository there, if one is kept for this one here.
        let core = self.core.read(cx);
        let manager = core.manager.clone();
        let tools = core.pr_tools();
        let paths = core.paths.clone();
        let asked = request.clone();
        // Let go however this ends without a worktree: the dialog, which lets
        // go of it too, can be closed by then.
        let room = HeldRoom::new(&paths, request.reservation.clone());
        cx.spawn_in(window, async move |this, cx| {
            // Before the folders: a worktree goes off the record once it is
            // listed, and could be missed the other way round.
            let records = paths.clone();
            let launches = cx
                .background_executor()
                .spawn(async move { LaunchesOnRecord::read(&records) })
                .await;
            let folders = this.update(cx, |this, cx| this.core.read(cx).host_folders.clone());
            let Ok(folders) = folders else {
                return;
            };
            let (local_repo, chosen) = (asked.local_repo.clone(), asked.repo.clone());
            let looked = cx
                .background_executor()
                .spawn(async move {
                    let (origin, prepare) = match (&local_repo, &manager) {
                        (Some(local), Some(manager)) => {
                            let manager = manager.lock();
                            (manager.origin_url(local), manager.repo_settings(local).prepare_script)
                        }
                        _ => (None, String::new()),
                    };
                    // Without one here there is nothing to clone it from.
                    let Some(local) = &local_repo else {
                        return Ok((runner, chosen, None, origin, prepare));
                    };
                    let on_record = chosen.as_deref().map(|repo| folders.repo_at(&machine, repo));
                    if let Some(None) = on_record {
                        return Ok((runner, chosen, None, origin, prepare));
                    }
                    let known = match on_record.flatten() {
                        Some(clone) => Some(clone),
                        None => host_worktrees::clone_to_use(
                            &runner,
                            &folders,
                            &machine,
                            local,
                            origin.as_deref(),
                        )?,
                    };
                    let used = match known {
                        Some(clone) => usable_clone(&runner, clone)?.cloned(),
                        None => None,
                    };
                    if let (None, Some(url)) = (&used, &origin) {
                        place_to_clone(&runner, &folders, &machine, url, &launches.worktrees())?;
                    }
                    let repo = used.as_ref().map(|clone| clone.path.clone());
                    // The one nobody chose.
                    let kept = used.filter(|clone| chosen.as_ref() != Some(&clone.path));
                    Ok::<_, String>((runner, repo, kept, origin, prepare))
                })
                .await;
            let (runner, repo, kept, origin, prepare) = match looked {
                Ok(looked) => looked,
                Err(error) => {
                    let _ = this.update(cx, |this, cx| this.fail_dialog(error, cx));
                    return;
                }
            };
            // To clone it, the host is given the address, with a token in its path.
            let to_clone = origin.as_deref().filter(|_| repo.is_none());
            if let Some(address) = to_clone.filter(|url| host_worktrees::may_hold_token(url)) {
                let Ok(answer) = this.update_in(cx, |_, window, cx| {
                    window.prompt(
                        gpui_kit::PromptLevel::Warning,
                        &format!("Send this repository's address to {}?", asked.machine),
                        Some(&format!(
                            "The address of its remote, {}, looks like it has a token in its path. {} needs that token to clone the repository, and keeps it in the clone, where others who can read that folder can see it.",
                            host_worktrees::shown_address(address),
                            asked.machine
                        )),
                        &["Send and Clone", "Cancel"],
                        cx,
                    )
                }) else {
                    return;
                };
                if answer.await != Ok(0) {
                    let _ = this.update(cx, |this, cx| this.stop_dialog_work(cx));
                    return;
                }
            }
            let started = cx
                .background_executor()
                .spawn(async move {
                    let start_from = match (&asked.start_from, &asked.local_repo) {
                        (Some(bookmark), Some(local)) => {
                            let start = StartOnHost::of_bookmark(&tools, local, bookmark);
                            // Not cloned only to find that out.
                            if repo.is_none() && !start.is_on_remote {
                                return Err(format!(
                                        "This Mac knows of no {} on the remote to start from. Push it first (or fetch, if it is there), or make the worktree on this Mac.",
                                        start.branch
                                    ));
                            }
                            Some(start.branch)
                        }
                        _ => None,
                    };
                    // Only a user who chose the host says that a clone which has
                    // another remote now is still the right one.
                    let accepted = kept
                        .filter(|_| asked.because.is_some())
                        .map(|kept| {
                            host_worktrees::probe_same_clone(&runner, &kept, origin.as_deref())
                        })
                        .transpose();
                    let started = accepted.and_then(|accepted| {
                        host_worktrees::start_worktree(
                            &runner,
                            &StartHostWorktree {
                                repo,
                                accepted,
                                origin,
                                name: asked.name.clone(),
                                branch: asked.branch.clone(),
                                use_existing_branch: asked.use_existing_branch,
                                start_from,
                                prepare_script: Some(prepare),
                                skip_list: false,
                            },
                        )
                    });
                    if let Ok(started) = &started
                        && let Some(path) = hosts::host_path(&asked.machine, &started.created.path)
                    {
                        room.attach(&path);
                    }
                    started
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match started {
                Ok(started) => {
                    let allowed = this.core.update(cx, |core, _| {
                        if core.host_folders.is_another_machine(
                            &request.machine,
                            &bound_identity.0,
                            &bound_identity.1,
                        ) {
                            return false;
                        }
                        core.host_folders.bind_machine(
                            &request.machine,
                            &bound_identity.0,
                            &bound_identity.1,
                        );
                        true
                    });
                    if !allowed {
                        return this.fail_dialog(
                            format!(
                                "{} is now the name of another machine, so nothing was added.",
                                request.machine
                            ),
                            cx,
                        );
                    }
                    this.host_worktree_started(&request, started, window, cx);
                }
                Err(error) => {
                    let error = this.with_agent_hint(&request.machine, error, cx);
                    this.fail_dialog(error, cx)
                }
            });
        })
        .detach();
    }

    /// `error`, with a word on forwarding this Mac's ssh-agent when git on
    /// `machine` was refused for want of a key.
    fn with_agent_hint(&self, machine: &str, error: String, cx: &App) -> String {
        let core = self.core.read(cx);
        let via = core.machines.iter().any(|m| m.name == machine && m.via);
        agent_hint(
            &error,
            machine,
            via,
            core.forward_agent_allowed(machine),
            core.agent_forward_status(machine),
        )
        .map_or(error.clone(), |hint| format!("{error}\n\n{hint}"))
    }

    fn host_worktree_started(
        &mut self,
        request: &HostWorktreeRequest,
        started: StartedHostWorktree,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let machine = &request.machine;
        let mut kept = HostRepo {
            machine: machine.clone(),
            path: started.repo.clone(),
            name: last_part(&started.repo),
            local_repo: request.local_repo.clone(),
            origin: started.origin.as_deref().map(RemoteId::of_clone),
            managed: started.cloned == Some(Cloned::New),
        };
        self.core.update(cx, |core, _| {
            core.host_folders.saw_remote(machine, &started.repo, kept.origin.as_ref());
            let known = core.host_folders.repo_at(machine, &started.repo);
            if let Some(on_record) = known.and_then(|known| known.origin.clone())
                && request.because.is_some()
                && started.cloned.is_none()
            {
                // Tempest chose the host. Only a user who did says that a
                // clone whose remote changed is still the right one, and that
                // tickets may follow there.
                kept.origin = Some(on_record);
            }
            core.host_folders.add_repo(kept);
            if started.cloned == Some(Cloned::New) {
                core.host_folders.prefer_repo(machine, &started.repo);
            }
        });
        self.core.update(cx, |core, cx| {
            // Made where another repository's was, which is gone then.
            let StartedHostWorktree { repo, created, listed, .. } = &started;
            if let Some(path) =
                core.hand_over_made_worktree(machine, repo, &created.path, &created.path, listed)
            {
                core.forget_replaced_worktrees(&[path], cx);
            }
        });
        if started.list_error.is_none() {
            let listed = &started.listed;
            self.apply_listed_worktrees(machine, &started.repo, listed, &[], window, cx);
        } else {
            // Only the new one is listed: the others are not gone. Nor is a folder
            // that led there taken for it: what is there is not known.
            self.core.update(cx, |core, _| {
                let (repo, listed) = (&started.repo, &started.listed);
                let made = hosts::host_path(machine, &started.created.path);
                core.settle_linked_worktrees(machine, repo, listed, made.as_deref());
                core.host_folders.add_listed(machine, &started.repo, &started.listed)
            });
        }
        self.host_folders_changed(cx);
        self.close_dialog(window, cx);
        // One can be in the sidebar already by a path that leads there.
        let folders = &self.core.read(cx).host_folders;
        let made =
            folders.kept_path_of(machine, &started.repo, &started.listed, &started.created.path);
        if let Some(path) = hosts::host_path(machine, made) {
            self.select_worktree(&path, window, cx);
        }
        let mut said = Vec::new();
        if let Some(because) = &request.because {
            said.push(format!(
                "This Mac is busy ({because}), so {} was made on {machine}.",
                request.name
            ));
        }
        if started.cloned == Some(Cloned::New) {
            said.push(format!("The repository was cloned to {} on {machine}.", started.repo));
        }
        said.extend(started.created.warnings.iter().cloned());
        said.extend(started.prepare_error.clone());
        if let Some(error) = &started.list_error {
            said.push(format!(
                "The worktrees shown for {machine} may be out of date, as it could not list \
                 them: {error}"
            ));
        }
        self.notice.set_opt((!said.is_empty()).then(|| said.join("\n")));
        cx.notify();
    }

    /// Make the folders kept for a repository on a host those its git
    /// lists, letting go of what was open in any that are gone. One that is
    /// not listed is only let go of if it is in `said_gone`
    /// ([`hosts::HostFolders::sync_worktrees`]); for the others git is asked
    /// again. So is it, before anything changes, about one that is kept for
    /// another repository.
    pub(super) fn apply_listed_worktrees(
        &mut self,
        machine: &str,
        repo: &str,
        listed: &HostListing,
        said_gone: &[String],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let SyncedWorktrees { in_doubt, contested, changed, .. } =
            self.use_listed_worktrees(machine, repo, listed, said_gone, window, cx);
        self.ask_for_worktrees_again(machine, repo, in_doubt, window, cx);
        let mut by_owner: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (path, owner) in contested {
            by_owner.entry(owner).or_default().push(path);
        }
        for (owner, paths) in by_owner {
            self.ask_for_worktrees_again(machine, &owner, paths, window, cx);
        }
        changed
    }

    /// [`Self::apply_listed_worktrees`] without asking again.
    fn use_listed_worktrees(
        &mut self,
        machine: &str,
        repo: &str,
        listed: &HostListing,
        said_gone: &[String],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> SyncedWorktrees {
        let synced = self.core.update(cx, |core, cx| {
            let settled = core.settle_linked_worktrees(machine, repo, listed, None);
            let mut synced = core.host_folders.sync_worktrees(machine, repo, listed, said_gone);
            synced.changed |= settled;
            core.forget_host_issues(&synced.gone, cx);
            synced
        });
        for path in &synced.gone {
            self.forget_host_folder(path, window, cx);
        }
        synced
    }
    /// Ask a host's git once more which worktrees a repository has, and let go
    /// of those `in_doubt` that it still does not list. They were not listed for
    /// it, or were for another repository too. One that was made again
    /// from another repository stays open and goes to that one, which is kept
    /// from then on if it was not. It is not asked about one that it is being
    /// asked about already.
    fn ask_for_worktrees_again(
        &mut self,
        machine: &str,
        repo: &str,
        mut in_doubt: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Ok(runner) = self.core.read(cx).bound_host_runner(machine) else {
            return;
        };
        self.core.update(cx, |core, _| {
            in_doubt.retain(|path| core.host_worktrees_in_doubt.insert(path.clone()));
        });
        if in_doubt.is_empty() {
            return;
        }
        let (bound_target, bound_id) = (runner.target.clone(), runner.id.clone());
        let (machine, repo) = (machine.to_owned(), repo.to_owned());
        let core = self.core.clone();
        let (ours, git) = (repos_for_hosts(&core.read(cx).repos), core.read(cx).pr_tools().git);
        let repos = &core.read(cx).host_folders.repos;
        let repos = repos.iter().filter(|kept| kept.machine == machine);
        let kept: Vec<String> = repos.map(|kept| kept.path.clone()).collect();
        let there = in_doubt.iter().filter_map(|path| hosts::parse_host_path(path));
        let there: Vec<String> = there.map(|(_, folder)| folder.to_owned()).collect();
        cx.spawn_in(window, async move |this, cx| {
            let main = repo.clone();
            let answer = cx
                .background_executor()
                .spawn(async move {
                    let again = host_worktrees::list_again(&runner, &main, &there, &kept)?;
                    let is_new = again.others.iter().any(|(there, _)| !kept.contains(&there.main));
                    let origins = if is_new { origins_of(&git, ours) } else { Vec::new() };
                    Ok::<_, String>((again, origins))
                })
                .await;
            let is_answered = |paths: &[String], cx: &mut gpui_kit::AsyncWindowContext| {
                core.update(cx, |core, _| {
                    for path in paths {
                        core.host_worktrees_in_doubt.remove(path);
                    }
                });
            };
            // Out of reach is not gone: the next sync finds them missing again.
            let Ok((again, origins)) = answer else {
                return is_answered(&in_doubt, cx);
            };
            // Nor is one that the host could not tell about. It is not asked
            // about it again right away.
            let (unsure, told): (Vec<String>, Vec<String>) =
                in_doubt.into_iter().partition(|path| {
                    hosts::parse_host_path(path)
                        .is_some_and(|(_, folder)| again.unsure.iter().any(|path| path == folder))
                });
            is_answered(&told, cx);
            let used = this.update_in(cx, |this, window, cx| {
                if !this.core.read(cx).host_folders.matches_saved_machine(
                    &machine,
                    &bound_target,
                    &bound_id,
                ) {
                    return;
                }
                let is_ours = |this: &AppView, path: &str, cx: &App| {
                    let folder = this.core.read(cx).host_folders.find(path);
                    folder.map(|folder| folder.repo.as_deref() == Some(&repo))
                };
                let mut replaced = told.clone();
                replaced.retain(|path| is_ours(this, path, cx) == Some(true));
                // First those that have such a worktree now: it is not this
                // repository's any more then.
                let mut changed = false;
                for (there, listed) in &again.others {
                    changed |= this.take_over_worktrees(
                        &machine, &repo, there, listed, &told, &origins, window, cx,
                    );
                }
                this.core.update(cx, |core, _| {
                    for path in &again.plain {
                        changed |=
                            core.host_folders.hand_over(&machine, &repo, path, None, again.asked);
                    }
                });
                // Not known when that one is gone itself: the others stay then.
                if let Some(listed) = &again.listed {
                    changed |= this.apply_listed_again(&machine, &repo, listed, &told, window, cx);
                }
                // One that leads to a worktree of the same one, which is kept by
                // git's path, is a plain folder now, but for the same work. Not if
                // it is another's: git can still list that for this one.
                let is_anothers = |path: &str| {
                    let mut links = again.others.iter().flat_map(|(_, listed)| {
                        let is_there = |there: &String| {
                            listed.worktrees.iter().any(|worktree| worktree.path == *there)
                        };
                        let links = listed.linked.iter();
                        links.filter(move |link| link.path.as_ref().is_some_and(is_there))
                    });
                    links.any(|link| link.kept == path) || again.plain.iter().any(|one| one == path)
                };
                let leads_to_own = |path: &str| {
                    let folder = hosts::parse_host_path(path).map(|(_, folder)| folder);
                    folder.is_some_and(|folder| !is_anothers(folder))
                        && again.listed.as_ref().is_some_and(|listed| {
                            listed.linked.iter().any(|link| {
                                Some(link.kept.as_str()) == folder
                                    && listed
                                        .worktrees
                                        .iter()
                                        .any(|one| Some(&one.path) == link.path.as_ref())
                            })
                        })
                };
                replaced
                    .retain(|path| is_ours(this, path, cx) == Some(false) && !leads_to_own(path));
                // A clone that was moved is another repository by its path, but
                // its worktrees are the same ones, for the same work. Then git
                // answers no more where it was, as when it was deleted.
                if again.listed.is_some() {
                    this.core.update(cx, |core, cx| core.forget_replaced_worktrees(&replaced, cx));
                }
                if changed {
                    this.synced_worktrees_changed(cx);
                }
            });
            is_answered(&unsure, cx);
            // This window was closed meanwhile: another one is to ask.
            if used.is_err() {
                core.update(cx, |core, cx| {
                    core.pending_host_syncs.entry(machine).or_insert(false);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Use what git lists for the repository `there`, which has a worktree now
    /// where `repo` had one. If it is not kept yet, it is from now on, as when a
    /// folder that is added turns out to be a repository: the worktree is shown
    /// under it. Not if that one was closed here meanwhile. `told` are the
    /// worktrees of `repo` that the host was asked about: of these, it lists only
    /// its own.
    #[allow(clippy::too_many_arguments)]
    fn take_over_worktrees(
        &mut self,
        machine: &str,
        repo: &str,
        there: &RepoProbe,
        listed: &HostListing,
        told: &[String],
        origins: &[(String, String)],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let is_wanted = self.core.update(cx, |core, _| {
            let folders = &mut core.host_folders;
            let found = found_repo(machine, there, origins);
            if folders.repo_at(machine, &there.main).is_some() {
                folders.saw_remote(machine, &there.main, found.origin.as_ref());
                return true;
            }
            let has_one = folders.of(machine).any(|folder| {
                folder.repo.as_deref() == Some(repo)
                    && listed.worktrees.iter().any(|worktree| {
                        let mut links = listed.linked.iter();
                        worktree.path == folder.path
                            || links.any(|link| {
                                link.kept == folder.path
                                    && link.path.as_ref() == Some(&worktree.path)
                            })
                    })
            });
            has_one && folders.add_repo(found).is_some()
        });
        if !is_wanted {
            return false;
        }
        let mut changed = false;
        self.core.update(cx, |core, _| {
            changed |= core.settle_linked_worktrees(machine, &there.main, listed, None);
            let folders = &mut core.host_folders;
            let is_told = |path: &str| {
                hosts::host_path(machine, path).is_some_and(|path| told.contains(&path))
            };
            for worktree in &listed.worktrees {
                let path = worktree.path.as_str();
                let kept = folders.kept_path_of(machine, &there.main, listed, path).to_owned();
                // Its main checkout can be kept by another path.
                if kept != path && listed.main_of(&there.main) == path {
                    continue;
                }
                if is_told(&kept) {
                    let to = (there.main.as_str(), worktree.branch.as_deref());
                    changed |= folders.hand_over(machine, repo, &kept, Some(to), listed.asked);
                }
                // One that leads to it by yet another path is no second worktree.
                for link in &listed.linked {
                    if link.path.as_deref() == Some(path)
                        && link.kept != kept
                        && is_told(&link.kept)
                    {
                        changed |= folders.hand_over(machine, repo, &link.kept, None, listed.asked);
                    }
                }
            }
        });
        changed | self.apply_listed_again(machine, &there.main, listed, &[], window, cx)
    }

    /// [`Self::apply_listed_worktrees`] for an answer to being asked again. It
    /// leaves worktrees that are kept for other repositories to the next sync:
    /// two that each list one of the other's would have the host asked in turns
    /// without end.
    fn apply_listed_again(
        &mut self,
        machine: &str,
        repo: &str,
        listed: &HostListing,
        said_gone: &[String],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let synced = self.use_listed_worktrees(machine, repo, listed, said_gone, window, cx);
        self.ask_for_worktrees_again(machine, repo, synced.in_doubt, window, cx);
        synced.changed
    }

    /// Save and show what a host's git was found to list.
    fn synced_worktrees_changed(&mut self, cx: &mut Context<Self>) {
        self.host_folders_changed(cx);
        self.core.update(cx, |core, cx| core.refresh_sidebar_info(cx));
        cx.notify();
    }

    /// Ask a host's git which worktrees its repositories have, and with
    /// `probe` also whether its plain folders are repositories (asked when
    /// the line comes up, and when a folder is added).
    pub(super) fn sync_host_repos(
        &mut self,
        machine: &str,
        probe: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let core = self.core.read(cx);
        if !self.host_connected(machine, cx) {
            return;
        }
        let Ok(runner) = core.bound_host_runner(machine) else {
            return;
        };
        let (bound_target, bound_id) = (runner.target.clone(), runner.id.clone());
        let repos: Vec<String> = core
            .host_folders
            .repos
            .iter()
            .filter(|repo| repo.machine == machine)
            .map(|repo| repo.path.clone())
            .collect();
        let plain: Vec<String> = if probe {
            core.host_folders
                .of(machine)
                .filter(|folder| folder.repo.is_none())
                .map(|folder| folder.path.clone())
                .collect()
        } else {
            Vec::new()
        };
        if repos.is_empty() && plain.is_empty() {
            return;
        }
        // Kept from before their repository here was, or could have worktrees
        // on hosts.
        let unlinked: Vec<(String, RemoteId)> = core
            .host_folders
            .repos
            .iter()
            .filter(|repo| probe && repo.machine == machine && repo.local_repo.is_none())
            .filter_map(|repo| Some((repo.path.clone(), repo.origin.clone()?)))
            .collect();
        let folders: Vec<_> = core.host_folders.of(machine).cloned().collect();
        let ours = repos_for_hosts(&core.repos);
        let git = core.pr_tools().git;
        let paths = core.paths.clone();
        let machine = machine.to_owned();
        cx.spawn_in(window, async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    if runner.verify().is_err() {
                        return None;
                    }
                    let mut listed: Vec<(String, HostListing)> = Vec::new();
                    for repo in &repos {
                        if runner.is_lost() {
                            return None;
                        }
                        if let Ok(entry) = host_worktrees::list_worktrees(&runner, repo) {
                            listed.push((repo.clone(), entry));
                        }
                    }
                    if runner.is_lost() {
                        return None;
                    }
                    // A plain folder that is the top of a working copy.
                    let mut found: Vec<(RepoProbe, HostListing, Vec<String>)> = Vec::new();
                    for dir in plain {
                        if runner.is_lost() {
                            return None;
                        }
                        let Ok(Some(probe)) = host_worktrees::probe_repo(&runner, &dir) else {
                            continue;
                        };
                        if probe.toplevel != dir {
                            continue;
                        }
                        // Not a second repository when its clone is kept by
                        // another path; not to be told apart, asked again later.
                        let main = host_worktrees::kept_main(&runner, &repos, &probe.main);
                        let Ok(main) = main else {
                            continue;
                        };
                        if let Some((_, _, probed_dirs)) =
                            found.iter_mut().find(|(known, _, _)| known.main == main)
                        {
                            probed_dirs.push(dir);
                            continue;
                        }
                        // The folder can be a worktree with a remote of its own.
                        let Ok(origin) = host_worktrees::remote_of_clone(&runner, &main) else {
                            continue;
                        };
                        if let Ok(listed) = host_worktrees::list_worktrees(&runner, &main) {
                            found.push((RepoProbe { main, origin, ..probe }, listed, vec![dir]));
                        }
                    }
                    if runner.is_lost() {
                        return None;
                    }
                    // Together: a worktree can have been made again from another.
                    let kept = listed.iter_mut().map(|(repo, listed)| (repo.as_str(), listed));
                    let new =
                        found.iter_mut().map(|(there, listed, _)| (there.main.as_str(), listed));
                    let mut all: Vec<(&str, &mut HostListing)> = kept.chain(new).collect();
                    host_worktrees::note_links(&runner, &folders, &mut all);
                    if runner.is_lost() {
                        return None;
                    }
                    let origins = if found.is_empty() && unlinked.is_empty() {
                        Vec::new()
                    } else {
                        origins_of(&git, ours)
                    };
                    let mut to_link: Vec<(String, String)> = Vec::new();
                    for (clone, remote) in unlinked {
                        if runner.is_lost() {
                            return None;
                        }
                        let now = || host_worktrees::remote_of_clone(&runner, &clone).ok()?;
                        if let Some(local) = repo_to_link(&remote, &origins, now) {
                            to_link.push((clone, local.to_owned()));
                        }
                    }
                    if runner.is_lost() {
                        return None;
                    }
                    let on_record = LaunchesOnRecord::read(&paths);
                    Some((listed, found, origins, to_link, on_record))
                })
                .await;
            let Some((listed, found, origins, to_link, on_record)) = outcome else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                this.core.update(cx, |core, cx| core.show_launches_on_record(on_record, cx));
                let Some(mut changed) = this.core.update(cx, |core, _| {
                    if !core.host_folders.has_saved_paths(&machine)
                        || !core.host_folders.matches_saved_machine(
                            &machine,
                            &bound_target,
                            &bound_id,
                        )
                    {
                        return None;
                    }
                    let bound = core.host_folders.bind_machine(&machine, &bound_target, &bound_id);
                    Some(bound)
                }) else {
                    return;
                };
                for (clone, local) in to_link {
                    this.core.update(cx, |core, _| {
                        changed |= core.host_folders.link_repo(&machine, &clone, &local);
                    });
                }
                for (there, listed, probed_dirs) in found {
                    let still_kept = this.core.update(cx, |core, _| {
                        if !probed_dirs.iter().any(|dir| {
                            core.host_folders.of(&machine).any(|folder| folder.path == *dir)
                        }) {
                            return false;
                        }
                        let kept = found_repo(&machine, &there, &origins);
                        core.host_folders.saw_remote(&machine, &there.main, kept.origin.as_ref());
                        core.host_folders.add_repo(kept);
                        core.host_folders.bind_machine(&machine, &bound_target, &bound_id);
                        true
                    });
                    if still_kept {
                        this.apply_listed_worktrees(
                            &machine,
                            &there.main,
                            &listed,
                            &[],
                            window,
                            cx,
                        );
                        changed = true;
                    }
                }
                for (repo, listed) in listed {
                    changed |=
                        this.apply_listed_worktrees(&machine, &repo, &listed, &[], window, cx);
                }
                if changed {
                    this.synced_worktrees_changed(cx);
                }
            });
        })
        .detach();
    }

    /// Ask for a new worktree of a repository on a host.
    pub(super) fn open_new_host_worktree(
        &mut self,
        machine: &str,
        repo: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("my-feature"));
        let branch = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Existing branch, or blank for a new one")
        });
        self.open_dialog(
            Dialog::NewHostWorktree {
                machine: machine.to_owned(),
                repo: repo.to_owned(),
                name,
                branch,
            },
            window,
            cx,
        );
    }

    /// How many terminals a folder on a host has open.
    fn host_terminals_open(&self, path: &str, cx: &App) -> usize {
        let core = self.core.read(cx);
        core.trees
            .get(path)
            .map(|tree| {
                tree.all_panes()
                    .iter()
                    .flat_map(|pane| pane.tabs.iter())
                    .filter(|tab| tab.terminal_id.is_some())
                    .count()
            })
            .unwrap_or_else(|| {
                core.hosted.values().filter(|hosted| hosted.worktree == path).count()
            })
    }

    /// Delete a worktree on a host, after asking: its folder there, and
    /// its branch if the user says so.
    pub(super) fn remove_host_worktree(
        &mut self,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (folder, another, bound) = {
            let core = self.core.read(cx);
            let Some(folder) = core.host_folders.find(path).cloned() else {
                return;
            };
            let another = core.host_is_another_machine(&folder.machine);
            let bound = core.bound_host_runner(&folder.machine);
            (folder, another, bound)
        };
        let Some(repo) = folder.repo.clone() else {
            return;
        };
        let machine = folder.machine.clone();
        if another {
            self.notice.set(format!(
                "{machine} is now the name of another machine, so this worktree cannot be deleted there. Remove its repository from the sidebar instead."
            ));
            cx.notify();
            return;
        }
        if !self.host_connected(&machine, cx) {
            self.notice.set(format!(
                "{machine} is out of reach, so this worktree cannot be deleted there. Delete it once the host is connected."
            ));
            cx.notify();
            return;
        }
        let bound = match bound {
            Ok(bound) => bound,
            Err(error) => {
                self.notice
                    .set(format!("The worktree could not be deleted on {machine}:\n{error}"));
                cx.notify();
                return;
            }
        };
        let open = self.host_terminals_open(path, cx);
        let path = path.to_owned();
        cx.spawn_in(window, async move |this, cx| {
            let runner = bound.clone();
            let (main, kept, folder_branch) =
                (repo.clone(), folder.path.clone(), folder.branch.clone());
            // What is deleted is what the user is asked about, wherever a link in
            // its path leads by then.
            let asked = cx
                .background_executor()
                .spawn(async move {
                    let found = match host_worktrees::worktree_at(&runner, &main, &kept) {
                        Ok(FoundAt::Worktree(found)) => Some(found),
                        // Nothing is closed for one that would not be deleted then.
                        Ok(FoundAt::Unsure) => return Err(host_worktrees::not_told(&kept)),
                        Ok(FoundAt::Nothing) | Err(_) => None,
                    };
                    let by_git = found.as_ref().map_or(&kept, |found| &found.path).clone();
                    let branch_name = match &found {
                        Some(found) => found.branch.as_deref(),
                        None => folder_branch.as_deref(),
                    };
                    // Looked up before checking uncommitted work and before asking,
                    // so a commit made during the checks or while the dialog is open
                    // keeps the branch.
                    let branch = match branch_name {
                        Some(name) => host_worktrees::branch_target(&runner, &main, name)
                            .ok()
                            .flatten()
                            .map(|at| BranchAt { name: name.to_owned(), at }),
                        None => None,
                    };
                    let dirty = host_worktrees::uncommitted_count(&runner, &by_git);
                    // Also without changes: in a folder that is ignored, git
                    // deletes a repository with the rest.
                    let work = host_worktrees::submodule_work(&runner, &by_git).ok();
                    Ok((by_git, branch, dirty, work))
                })
                .await;
            let (by_git, branch, dirty, work) = match asked {
                Ok(asked) => asked,
                Err(error) => {
                    let _ = this.update(cx, |this, cx| {
                        this.notice.set(format!(
                            "The worktree could not be deleted on {machine}:\n{error}. Try again \
                             in a moment."
                        ));
                        cx.notify();
                    });
                    return;
                }
            };
            let mut detail = vec![format!("Its folder on {machine} is removed: {by_git}.")];
            let sub_dirty = work.map(|it| it.uncommitted);
            let submodules = work.map(|it| it.commits);
            match (&dirty, sub_dirty) {
                (Ok(0), Some(false)) => {}
                (Ok(0), Some(true)) => detail.push(
                    "A submodule or other repository in it has uncommitted changes, which will be \
                     lost."
                        .to_owned(),
                ),
                (Ok(count), Some(true)) => detail.push(format!(
                    "{count} {} uncommitted changes there, and a submodule or other repository in \
                     it has uncommitted changes, which will be lost.",
                    if *count == 1 { "file has" } else { "files have" }
                )),
                (Ok(count), Some(false)) if *count > 0 => detail.push(format!(
                    "{count} {} uncommitted changes there, which will be lost.",
                    if *count == 1 { "file has" } else { "files have" }
                )),
                (Ok(count), None) if *count > 0 => detail.push(format!(
                    "{count} {} uncommitted changes there, which will be lost. Whether a \
                     submodule or other repository in it has uncommitted changes could not be \
                     checked; any there are lost.",
                    if *count == 1 { "file has" } else { "files have" }
                )),
                _ => detail.push(
                    "Whether it has uncommitted changes could not be checked; any there are lost."
                        .to_owned(),
                ),
            }
            match submodules {
                Some(false) => {}
                Some(true) => detail.push(
                    "A submodule or other repository in it has commits or stashes that are on no \
                     remote branch, which will be lost."
                        .to_owned(),
                ),
                None => detail.push(
                    "Whether a submodule or other repository in it has commits or stashes that are \
                     on no remote branch could not be checked; any there are lost."
                        .to_owned(),
                ),
            }
            if open > 0 {
                detail.push(format!(
                    "{open} of its terminals {} still open, and will be closed.",
                    if open == 1 { "is" } else { "are" }
                ));
            }
            let with_branch =
                branch.as_ref().map(|branch| format!("Delete with Branch {}", branch.name));
            let mut answers: Vec<&str> = Vec::new();
            if let Some(with_branch) = &with_branch {
                answers.push(with_branch);
            }
            answers.extend(["Delete Worktree", "Cancel"]);
            let Ok(answer) = this.update_in(cx, |_, window, cx| {
                window.prompt(
                    gpui_kit::PromptLevel::Warning,
                    &format!("Delete the worktree {} on {machine}?", folder.name),
                    Some(&detail.join(" ")),
                    &answers,
                    cx,
                )
            }) else {
                return;
            };
            let Ok(answer) = answer.await else {
                return;
            };
            let delete_branch = match (answer, with_branch.is_some()) {
                (0, true) => branch.clone(),
                (0, false) | (1, true) => None,
                _ => return,
            };
            // Its tabs first, which ends what runs in them.
            let _ =
                this.update_in(cx, |this, window, cx| this.forget_host_folder(&path, window, cx));
            let Ok(deletion) =
                this.update(cx, |this, cx| this.core.read(cx).host_deletion(folder, repo, by_git))
            else {
                return;
            };
            let changes = SubmoduleWork::uncommitted_with(work, dirty.ok().map(|count| count > 0));
            let removal = HostRemoval::agreed(changes, submodules);
            let (deletion, deleted) = cx
                .background_executor()
                .spawn(async move {
                    let deleted = deletion.run(&bound, removal, delete_branch.as_ref());
                    (deletion, deleted)
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                let failed = format!("The worktree could not be deleted on {machine}");
                let is_gone = deleted.is_gone;
                let said =
                    this.host_deletion_ended(deletion, deleted, is_gone, &failed, window, cx);
                if !said.is_empty() {
                    this.notice.set(said.join("\n"));
                }
            });
        })
        .detach();
    }

    /// Show how deleting a worktree on a host ended, and return what the user is
    /// to be told. `is_gone` says that it is gone although that `failed`.
    fn host_deletion_ended(
        &mut self,
        deletion: HostDeletion,
        deleted: HostDeleted,
        is_gone: bool,
        failed: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<String> {
        let HostDeletion { folder, repo, path, by_git, local_repo, .. } = deletion;
        let HostDeleted { removed, listed, unlinked_at, ticket_warning, done_ticket, .. } = deleted;
        let mut said = Vec::new();
        let gone = (removed.is_ok() || is_gone).then(|| path.clone());
        match removed {
            Ok(branch_error) => {
                said.extend(branch_error.map(|error| {
                    format!("The worktree was deleted, but its branch was not:\n{error}")
                }));
                said.extend(ticket_warning);
                self.core.update(cx, |core, cx| {
                    core.issue_links.remove_as_of(&path, unlinked_at);
                    if let Some(ticket) = &done_ticket {
                        core.clear_local_claim(ticket);
                    }
                    // Its place may go to the next ticket right away.
                    if let Some(local) = &local_repo {
                        core.trigger_linear_pickup_for_repo(local, false, cx);
                    }
                });
            }
            Err(error) => {
                said.push(format!("{failed}:\n{error}"));
                // The listing below may fail, or not tell about it. It
                // finds out if the worktree is gone after all.
                self.core.update(cx, |core, cx| match is_gone {
                    true => core.forget_host_issues(std::slice::from_ref(&path), cx),
                    false => core.host_folders.put_back(folder.clone(), &by_git),
                });
            }
        }
        // Whatever is still there is shown again.
        if let Ok(listed) = listed {
            let gone = gone.as_slice();
            self.apply_listed_worktrees(&folder.machine, &repo, &listed, gone, window, cx);
        }
        self.host_folders_changed(cx);
        cx.notify();
        said
    }

    /// The end of [`AppCore::archive_host_worktree`]: the worktree leaves the
    /// sidebar, or gets its tabs back.
    fn host_worktree_archived(
        &mut self,
        deletion: HostDeletion,
        deleted: HostDeleted,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = deletion.path.clone();
        let name = format!("{} on {}", deletion.folder.name, deletion.folder.machine);
        // Git drops a worktree also if its folder could not be deleted.
        let dropped = deleted.listed.as_ref().is_ok_and(|listed| {
            let mut there = listed.worktrees.iter().chain(&listed.unsure);
            !there.any(|worktree| worktree.path == deletion.by_git)
        });
        let is_gone = deleted.removed.is_ok() || deleted.is_gone || dropped;
        if is_gone {
            self.core.update(cx, |core, cx| {
                core.set_aside.remove(&path);
                core.forget_for_good(&path, cx);
            });
            self.forget_host_folder(&path, window, cx);
        } else {
            self.core.update(cx, |core, cx| core.put_worktree_back(&path, cx));
        }
        let failed = match is_gone {
            true => format!("{name} is archived, but not all of it could be deleted"),
            false => format!("{name} was not archived after all"),
        };
        let said = self.host_deletion_ended(deletion, deleted, is_gone, &failed, window, cx);
        if !said.is_empty() {
            self.core.update(cx, |core, cx| core.show_notice(said.join("\n"), cx));
        }
    }

    /// Take a repository on a host out of the sidebar, with its
    /// worktrees, after asking. Nothing on the host is touched.
    pub(super) fn remove_host_repo(
        &mut self,
        machine: &str,
        repo: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let core = self.core.read(cx);
        let Some(kept) = core.host_folders.repo_at(machine, repo).cloned() else {
            return;
        };
        let paths: Vec<String> = core
            .host_folders
            .worktrees_of(&kept)
            .iter()
            .map(|folder| folder.worktree_path())
            .collect();
        let open: usize = paths.iter().map(|path| self.host_terminals_open(path, cx)).sum();
        let out_of_reach = !core.host_is_another_machine(machine)
            && core
                .machines
                .iter()
                .find(|known| known.name == machine)
                .is_some_and(|known| !known.is_connected());
        if open > 0 && out_of_reach {
            self.notice.set(format!(
                "{machine} is out of reach, so the terminals of this repository cannot be closed. Remove it once the host is connected."
            ));
            cx.notify();
            return;
        }
        let mut detail = format!(
            "{} and its worktrees leave the sidebar. Nothing on {machine} is deleted.",
            kept.name
        );
        if open > 0 {
            detail.push_str(&format!(
                " {open} of their terminals {} still open, and will be closed.",
                if open == 1 { "is" } else { "are" }
            ));
        }
        let answer = window.prompt(
            gpui_kit::PromptLevel::Warning,
            &format!("Remove {} on {machine} from the sidebar?", kept.name),
            Some(&detail),
            &["Remove", "Cancel"],
            cx,
        );
        let (machine, repo) = (machine.to_owned(), repo.to_owned());
        cx.spawn_in(window, async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let _ = this.update_in(cx, |this, window, cx| {
                let gone = this.core.update(cx, |core, _| {
                    let gone = core.host_folders.remove_repo(&machine, &repo);
                    // Invalidate any in-flight move or host launch bound to this repo link.
                    core.bump_host_launch_epoch(&machine);
                    gone
                });
                for path in gone {
                    this.forget_host_folder(&path, window, cx);
                }
                this.host_folders_changed(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// The rows of a repository on a host that has no counterpart here:
    /// its name, and under it its worktrees.
    pub(super) fn render_host_repo(
        &self,
        repo: &HostRepo,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let group = SharedString::from(format!("host-repo-{}-{}", repo.machine, repo.path));
        let (machine, path) = (repo.machine.clone(), repo.path.clone());
        let another = self.core.read(cx).host_is_another_machine(&repo.machine);
        let mut rows = vec![
            div()
                .id(SharedString::from(format!("host-repo-{}-{}", repo.machine, repo.path)))
                .group(group.clone())
                .h(px(24.))
                .pl(px(26.))
                .pr_2()
                .flex()
                .items_center()
                .gap_1p5()
                .rounded_md()
                .text_color(theme::subtext())
                .hover(|style| style.bg(theme::surface0()).text_color(theme::text()))
                .child(Icon::new(IconName::FolderGit2).with_size(px(13.)))
                .child(
                    div()
                        .flex_1()
                        .truncate()
                        .text_size(px(11.))
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .child(repo.name.to_uppercase()),
                )
                .when(!another, |row| {
                    row.child(
                        div()
                            .id(SharedString::from(format!(
                                "host-repo-new-{}-{}",
                                repo.machine, repo.path
                            )))
                            .size(px(20.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_sm()
                            .text_color(theme::overlay())
                            .invisible()
                            .group_hover(group, |style| style.visible())
                            .hover(|style| style.bg(theme::surface1()).text_color(theme::text()))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.open_new_host_worktree(&machine, &path, window, cx);
                            }))
                            .child(Icon::new(IconName::Plus).with_size(px(12.))),
                    )
                })
                .into_any_element(),
        ];
        let group_key = hosts::host_path(&repo.machine, &repo.path);
        let (folders, manual_order) = {
            let core = self.core.read(cx);
            let paired: Vec<(String, hosts::HostFolder)> = core
                .host_folders
                .worktrees_of(repo)
                .into_iter()
                .map(|folder| (folder.worktree_path(), folder.clone()))
                .collect();
            let ordered: Vec<hosts::HostFolder> = match group_key.as_deref() {
                Some(key) => core
                    .ordered_worktree_items_for(key, &paired, |(path, _)| path.as_str())
                    .into_iter()
                    .map(|(_, folder)| folder.clone())
                    .collect(),
                None => paired.into_iter().map(|(_, folder)| folder).collect(),
            };
            (ordered, core.worktree_order() == tempest_core::config::WorktreeOrder::Manual)
        };
        for folder in &folders {
            rows.push(self.render_host_folder(
                folder,
                false,
                px(38.),
                group_key.as_deref(),
                manual_order,
                cx,
            ));
        }
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use tempest_core::placement::PlacementConfig;

    #[test]
    fn a_host_that_cannot_run_a_program_does_not_show_a_sign_in() {
        let Some(far) = host_fs::test_support::ScratchHost::start("tu") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let host = SessionHost::from_client(far.client.clone());
        let runner = HcRunner { host, machine: "box".into() };
        let folder = Some("/srv/https://me:s3cret@a.test/x");
        let error = runner.run(&["git", "status"], folder, host_worktrees::QUICK).unwrap_err();
        assert!(error.contains("a.test/x") && !error.contains("s3cret"), "{error}");
        let folder = Some("/srv/https://a.test/x?account=me@s3cret.test");
        let error = runner.run(&["git", "status"], folder, host_worktrees::QUICK).unwrap_err();
        assert!(!error.contains("s3cret"), "{error}");
    }

    #[test]
    fn an_unlinked_clone_is_linked_if_its_remote_is_still_the_one_on_record() {
        let here = |path: &str, url: &str| (path.to_owned(), url.to_owned());
        let named = [here("/other", "git@a.test:team/other"), here("/app", "git@a.test:team/app")];
        let id = RemoteId::of("https://a.test/team/app.git").unwrap();
        let has = |url: &str| Some(url.to_owned());
        assert_eq!(repo_to_link(&id, &named, || has("git@a.test:team/app")), Some("/app"));
        assert_eq!(repo_to_link(&id, &named, || has("git@a.test:team/new")), None);
        assert_eq!(repo_to_link(&id, &named, || None), None);
        // Another project that is here too was put there.
        assert_eq!(repo_to_link(&id, &named, || has("git@a.test:team/other")), None);
        // Its machine is not asked where it cannot be any of them.
        let unasked = || panic!("the machine was asked");
        assert_eq!(repo_to_link(&id, &named[..1], unasked), None);

        // On a server that may tell capitals apart, both can be here. This id is
        // from before they counted, so the clone's own remote says which it is.
        let old =
            serde_json::json!("5b759bcc0f14e50f9378370200732dfccaaf293a0053cc276b9d426bce263743");
        let old: RemoteId = serde_json::from_value(old).unwrap();
        let both = [here("/small", "git@a.test:team/app"), here("/big", "git@a.test:team/App")];
        assert_eq!(repo_to_link(&old, &both, || has("https://a.test/team/App")), Some("/big"));
        assert_eq!(repo_to_link(&old, &both, || has("https://a.test/team/app")), Some("/small"));
        assert_eq!(repo_to_link(&old, &both, || has("https://a.test/Team/app")), None);
        // One saved since is of one of them alone.
        assert_eq!(repo_to_link(&id, &both, || has("https://a.test/team/App")), None);

        // As saved before TEM-148: the digest of `[2001/team/app`, whichever
        // server it was.
        let old = "fc1ad158f1bfcea3152d64c0e692166f77ece3ea838e3bb1d779da082c939cf5";
        let old: RemoteId = serde_json::from_value(serde_json::json!(old)).unwrap();
        let on_ipv6 = [
            here("/one", "ssh://git@[2001:db8::1]/team/app.git"),
            here("/two", "ssh://git@[2001:db8::2]/team/app.git"),
        ];
        let now = || has("git@[2001:db8:0::2]:team/app.git");
        assert_eq!(repo_to_link(&old, &on_ipv6, now), Some("/two"));
        let now = || has("ssh://git@[2001:db8::3]/team/app.git");
        assert_eq!(repo_to_link(&old, &on_ipv6, now), None);
        // That one here is on such a server changes nothing for the others.
        let mixed = [named[1].clone(), on_ipv6[0].clone()];
        let other = RemoteId::of("git@a.test:team/old").unwrap();
        assert_eq!(repo_to_link(&other, &mixed, || has("git@a.test:team/app")), None);
    }

    #[test]
    fn a_found_clone_is_linked_to_the_repository_whose_capitals_it_has() {
        let here = |path: &str, url: &str| (path.to_owned(), url.to_owned());
        let both = [here("/small", "git@a.test:team/app"), here("/big", "git@a.test:team/App")];
        let linked = |url: &str, origins: &[(String, String)]| {
            let there = RepoProbe {
                main: "/srv/app".into(),
                toplevel: "/srv/app".into(),
                origin: Some(url.into()),
            };
            found_repo("box", &there, origins).local_repo
        };
        assert_eq!(linked("https://a.test/team/App.git", &both).as_deref(), Some("/big"));
        assert_eq!(linked("https://a.test/team/App.git", &both[..1]), None);
        let github = [here("/app", "git@github.com:owner/app")];
        assert_eq!(linked("https://github.com/Owner/App", &github).as_deref(), Some("/app"));
    }

    #[test]
    fn a_bound_runner_runs_nothing_on_another_machine_of_the_same_name() {
        let Some(far) = host_fs::test_support::ScratchHost::start("tb") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let runner = || HcRunner {
            host: SessionHost::from_client(far.client.clone()),
            machine: far.machine.clone(),
        };
        let machines = far.client.machines().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let mark = scratch.path().join("ran");
        let touch = ["touch", mark.to_str().unwrap()];

        // Bound to the machine the name leads to, it runs there.
        let bound = BoundHcRunner::new(runner(), &machines).unwrap();
        let out = bound.run(&touch, None, host_worktrees::QUICK).unwrap();
        assert_eq!(out.code, Some(0), "{}", out.stderr);
        assert!(mark.exists());
        std::fs::remove_file(&mark).unwrap();

        // Another machine under that name: by its id, or by how it is reached.
        let elsewhere = [
            BoundHcRunner {
                id: "another".into(),
                ..BoundHcRunner::new(runner(), &machines).unwrap()
            },
            BoundHcRunner {
                target: "elsewhere".into(),
                ..BoundHcRunner::new(runner(), &machines).unwrap()
            },
        ];
        for bound in elsewhere {
            let error = bound.run(&touch, None, host_worktrees::QUICK).unwrap_err();
            assert!(error.contains("another machine"), "{error}");
            assert!(!mark.exists());
        }

        // No machine of that name.
        let nowhere = HcRunner { machine: "nowhere".into(), ..runner() };
        assert!(BoundHcRunner::new(nowhere, &machines).is_err());

        // One that did not say which it is could be any other that does not.
        let unnamed: Vec<_> = machines
            .into_iter()
            .map(|machine| tempest_hc::Machine { id: String::new(), ..machine })
            .collect();
        let error = BoundHcRunner::new(runner(), &unnamed).err().unwrap();
        assert!(error.contains("did not say which machine"), "{error}");
    }

    /// A clone kept by a path that goes through a link stays one repository
    /// when its main checkout, or a worktree of it, is added by git's path.
    #[gpui_kit::test]
    fn a_moved_clone_added_by_git_s_path_is_not_a_second_repository(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::super::test_support::{app_on_repo, eventually, git};
        use crate::host_fs::test_support::ScratchHost;
        use tempest_term::hosted::SessionHost;

        let Some(host) = ScratchHost::start_with_isolated_home("tm") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let home = host.far_home.as_ref().unwrap().path().canonicalize().unwrap();
        let (scratch, view, cx) = app_on_repo(cx);
        let at = |path: &str| home.join(path).display().to_string();
        let (kept, moved, task) = (at("srv/app"), at("data/app"), at("data/task"));
        git(&scratch.repo, &["clone", "-q", ".", &moved]);
        git(std::path::Path::new(&moved), &["worktree", "add", "-q", "-b", "task", &task]);
        std::fs::create_dir(home.join("srv")).unwrap();
        std::os::unix::fs::symlink(&moved, &kept).unwrap();

        let machines = host.client.machines().unwrap();
        let on_host = |path: &str| hosts::host_path("box", path).unwrap();
        let repo_at = |path: &str| HostRepo {
            machine: "box".into(),
            path: path.to_owned(),
            name: "app".into(),
            local_repo: None,
            origin: None,
            managed: false,
        };
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host = Some(SessionHost::from_client(host.client.clone()));
                core.machines = machines;
                core.host_folders.add_repo(repo_at(&kept));
                core.host_folders.add("box", &task).unwrap();
            });
        });
        let kept_now = |cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, cx| {
                let folders = &app.core.read(cx).host_folders;
                let repos: Vec<String> = folders.repos.iter().map(|r| r.path.clone()).collect();
                let mut listed: Vec<_> =
                    folders.of("box").map(|f| (f.path.clone(), f.repo.clone())).collect();
                listed.sort();
                (repos, listed)
            })
        };
        let of_kept = |path: &String| (path.clone(), Some(kept.clone()));
        let expected = (vec![kept.clone()], vec![of_kept(&task), of_kept(&kept)]);

        // The worktree is asked about, as when it is added: it is one of the
        // repository that is there.
        view.update_in(cx, |app, window, cx| app.sync_host_repos("box", true, window, cx));
        eventually(cx, "the worktree is the repository's", |cx| kept_now(cx).1.len() == 2);
        assert_eq!(kept_now(cx), expected);

        // Adding the main checkout by git's path goes to the one that is there.
        view.update_in(cx, |app, window, cx| {
            app.open_add_host_folder("box", window, cx);
            app.submit_add_host_folder("box".into(), moved.clone(), window, cx);
        });
        eventually(cx, "the folder is gone to", |cx| {
            view.read_with(cx, |app, _| app.selected.as_deref() == Some(on_host(&kept).as_str()))
        });
        assert_eq!(kept_now(cx), expected);

        // One that is in the sidebar already is no repository either.
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders.moved_mains.clear();
                core.host_folders.add("box", &moved).unwrap();
            });
            app.sync_host_repos("box", true, window, cx);
        });
        eventually(cx, "the host has answered", |cx| {
            view.read_with(cx, |app, cx| !app.core.read(cx).host_folders.moved_mains.is_empty())
        });
        assert_eq!(kept_now(cx).0, expected.0);

        // Taken out of the sidebar while the host is asked, it does not come back.
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| core.host_folders.remove(&on_host(&moved)));
            app.open_add_host_folder("box", window, cx);
            app.submit_add_host_folder("box".into(), moved.clone(), window, cx);
            app.core.update(cx, |core, _| core.host_folders.remove_repo("box", &kept));
        });
        eventually(cx, "the folder that was asked for is gone to", |cx| {
            view.read_with(cx, |app, _| app.selected.as_deref() == Some(on_host(&moved).as_str()))
        });
        eventually(cx, "it is a repository of its own", |cx| kept_now(cx).0 == [moved.clone()]);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders.remove_repo("box", &moved);
                core.host_folders.add_repo(repo_at(&kept));
                let now = std::time::Instant::now();
                let listed = HostListing::of_one_made(&kept, now, now);
                core.host_folders.add_listed("box", &kept, &listed);
            });
        });

        // Another machine that has taken the name is not sent the kept paths.
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.machines[0].id = "another".into();
            });
            app.open_add_host_folder("box", window, cx);
            app.submit_add_host_folder("box".into(), moved.clone(), window, cx);
        });
        eventually(cx, "the folder is not added", |cx| {
            view.read_with(cx, |app, _| {
                let error = app.dialog.as_ref().and_then(|state| state.error.clone());
                error.is_some_and(|error| error.contains("another machine"))
            })
        });
        view.update_in(cx, |app, window, cx| {
            app.close_dialog(window, cx);
            app.core.update(cx, |core, _| core.machines = host.client.machines().unwrap());
        });

        // Where the link leads now counts, not where it led when last asked.
        let other = at("data/other");
        git(&scratch.repo, &["clone", "-q", ".", &other]);
        std::fs::remove_file(&kept).unwrap();
        std::os::unix::fs::symlink(&other, &kept).unwrap();
        view.update_in(cx, |app, window, cx| {
            app.open_add_host_folder("box", window, cx);
            app.submit_add_host_folder("box".into(), moved.clone(), window, cx);
        });
        eventually(cx, "the folder itself is gone to", |cx| {
            view.read_with(cx, |app, _| app.selected.as_deref() == Some(on_host(&moved).as_str()))
        });
    }

    #[test]
    fn a_refused_key_points_at_forwarding_the_agent() {
        let refused = "Cloning git@github.com:me/app.git failed:\ngit@github.com: Permission denied (publickey).";
        assert_eq!(agent_hint("Cloning x failed:\nnot found", "box", false, false, None), None);
        let off = agent_hint(refused, "box", false, false, None).unwrap();
        assert!(off.contains("turn on Forward SSH agent for box in Settings → SSH Hosts"), "{off}");
        let via = agent_hint(refused, "box", true, false, None).unwrap();
        assert!(!via.contains("Forward SSH agent"), "{via}");
        let failed = AgentForwardStatus::Failed("box did not answer".into());
        let why = agent_hint(refused, "box", false, true, Some(&failed)).unwrap();
        assert!(why.ends_with("box did not answer"), "{why}");
        let on =
            agent_hint(refused, "box", false, true, Some(&AgentForwardStatus::Active)).unwrap();
        assert!(on.contains("ssh-add -l"), "{on}");
        let starting = agent_hint(refused, "box", false, true, Some(&AgentForwardStatus::Starting));
        assert!(starting.unwrap().contains("try again"));
    }

    fn load(load: f64, cores: u32) -> MachineLoad {
        MachineLoad { load, cores, ..MachineLoad::default() }
    }

    fn measured(local: MachineLoad, host: MachineLoad) -> Snapshot {
        let limits = PlacementConfig::default().limits();
        Snapshot {
            local: Some(local),
            local_limits: Some(limits),
            hosts: vec![Candidate { machine: "box".into(), load: Some(host), limits }],
            occupied: Default::default(),
        }
    }

    /// `snapshot` as what was measured, with no reservations on file.
    fn none_on_file(snapshot: Snapshot) -> Box<Measured> {
        Box::new(Measured { counted: snapshot.clone(), uncounted: snapshot })
    }

    #[test]
    fn the_dialog_says_where_the_worktree_goes_and_why() {
        let any = AutomaticHosts::default();
        let mut state = PlaceState {
            place: Place::Auto,
            repo_path: "/repo".into(),
            hosts: vec!["box".into()],
            vcs: VcsType::Git,
            no_remote: false,
            measured: Some(none_on_file(measured(load(2.0, 8), load(0.1, 4)))),
            decided: None,
        };
        let here = Placement::Here { busy: None };
        assert_eq!(
            place_hint(&state, &here, &any, Takers::Connected),
            "This Mac has room (load 2.0 on 8 cores): it is made here."
        );
        let there =
            Placement::Host { machine: "box".into(), because: Some("load 20.0 on 8 cores".into()) };
        assert_eq!(
            place_hint(&state, &there, &any, Takers::Connected),
            "This Mac is busy (load 20.0 on 8 cores), so it is made on box."
        );
        let busy = |unread: &[&str]| Placement::Here {
            busy: Some(BusyHere {
                because: "7 agents working".into(),
                unread: unread.iter().map(|host| (*host).to_owned()).collect(),
                unlisted: None,
            }),
        };
        let (stuck, unread) = (busy(&[]), busy(&["box"]));
        assert!(
            place_hint(&state, &stuck, &any, Takers::Connected)
                .contains("no host that takes new worktrees has room")
        );
        assert_eq!(
            place_hint(&state, &unread, &any, Takers::Connected),
            "This Mac is busy (7 agents working), but no host that takes new worktrees is known to have room (the load of box could not be read): it is made here."
        );
        assert!(
            place_hint(&state, &stuck, &any, Takers::NotConnected).contains("Settings → SSH Hosts")
        );
        assert_eq!(
            place_hint(&state, &stuck, &any, Takers::Unknown),
            "This Mac is busy (7 agents working). herdr-core is not answering, so Tempest cannot tell which hosts are connected: it is made here."
        );
        state.measured = None;
        assert_eq!(
            place_hint(&state, &here, &any, Takers::Connected),
            "It is made here unless this Mac is busy."
        );
        assert_eq!(
            place_hint(&state, &here, &any, Takers::Unknown),
            "herdr-core is not answering, so Tempest cannot tell which hosts are connected: it is made here."
        );
        assert_eq!(
            place_hint(&state, &here, &any, Takers::NotConnected),
            "No host that Automatic may choose is connected: it is made here."
        );
        state.place = Place::Here;
        assert_eq!(place_hint(&state, &there, &any, Takers::Connected), "It is made on this Mac.");
        state.place = Place::Host("box".into());
        let on_box = place_hint(&state, &here, &any, Takers::Connected);
        assert!(on_box.starts_with("It is made on box") && !on_box.contains("jj"), "{on_box}");

        // What the repository's settings say comes before what the hosts do.
        let only = |hosts: &[&str]| AutomaticHosts {
            mode: AutomaticHostsMode::Selected,
            hosts: hosts.iter().map(|host| (*host).to_owned()).collect(),
        };
        let hint = place_hint(&state, &here, &only(&["vps"]), Takers::Connected);
        assert!(
            hint.ends_with("Repository Settings keep Automatic from using it for this repository.")
        );
        assert!(
            !place_hint(&state, &here, &only(&["box"]), Takers::Connected)
                .contains("Repository Settings")
        );
        state.place = Place::Auto;
        let hint = place_hint(&state, &stuck, &only(&["vps"]), Takers::Connected);
        assert!(hint.contains("no host selected for this repository has room"), "{hint}");
        let hint = place_hint(&state, &unread, &only(&["box"]), Takers::Connected);
        assert!(hint.contains("for this repository is known to have room (the load of"), "{hint}");
        let hint = place_hint(&state, &stuck, &only(&["vps"]), Takers::NotConnected);
        assert!(hint.contains("None of the hosts above is connected, selected in"), "{hint}");
        let here_only = AutomaticHosts { mode: AutomaticHostsMode::ThisMac, hosts: vec![] };
        let hint = place_hint(&state, &stuck, &here_only, Takers::NotConnected);
        assert!(hint.contains("keep this repository's work on this Mac"), "{hint}");

        // A Jujutsu repository is a Git one there, whoever chose the host.
        state.vcs = VcsType::Jj;
        for (place, chosen) in [(Place::Host("box".into()), &here), (Place::Auto, &there)] {
            state.place = place;
            let hint = place_hint(&state, chosen, &any, Takers::Connected);
            assert!(hint.contains("on box") && hint.contains("have not pushed"), "{hint}");
        }
        assert!(!place_hint(&state, &here, &any, Takers::Connected).contains("Git"));
        state.no_remote = true;
        assert!(place_hint(&state, &here, &any, Takers::Connected).contains("no remote"));
    }

    /// What `box` said its git lists, `second` seconds after `start`.
    fn listing(start: std::time::Instant, second: u64, paths: &[&str]) -> HostListing {
        HostListing {
            asked: start + Duration::from_secs(second),
            answered: start + Duration::from_secs(second + 1),
            worktrees: paths
                .iter()
                .map(|path| hosts::ListedHostWorktree { path: (*path).to_owned(), branch: None })
                .collect(),
            unsure: Vec::new(),
            moved: None,
            linked: Vec::new(),
        }
    }

    /// The repository `/r` on `box` is kept, with these worktrees.
    fn keep_repo(
        app: &mut AppView,
        listed: &HostListing,
        window: &mut Window,
        cx: &mut Context<AppView>,
    ) {
        let repo = serde_json::json!({ "machine": "box", "path": "/r", "name": "r" });
        app.core.update(cx, |core, _| {
            core.host_folders.add_repo(serde_json::from_value(repo).unwrap());
        });
        app.apply_listed_worktrees("box", "/r", listed, &[], window, cx);
    }

    /// `/w/task`, as asked for in the New Worktree dialog, and as made.
    fn task(listed: HostListing) -> (HostWorktreeRequest, StartedHostWorktree) {
        let request = HostWorktreeRequest {
            machine: "box".into(),
            repo: Some("/r".into()),
            local_repo: None,
            name: "task".into(),
            branch: None,
            use_existing_branch: false,
            start_from: None,
            because: None,
            reservation: None,
        };
        let started = StartedHostWorktree {
            repo: "/r".into(),
            origin: None,
            cloned: None,
            created: host_worktrees::CreatedHostWorktree {
                path: "/w/task".into(),
                branch: "task".into(),
                base: None,
                commit: None,
                warnings: Vec::new(),
            },
            listed,
            list_error: None,
            prepare_error: None,
        };
        (request, started)
    }

    fn task_is_made(
        app: &mut AppView,
        listed: HostListing,
        list_error: Option<&str>,
        window: &mut Window,
        cx: &mut Context<AppView>,
    ) {
        let (request, mut started) = task(listed);
        started.list_error = list_error.map(str::to_owned);
        app.host_worktree_started(&request, started, window, cx);
    }

    /// A clone's remote was changed on the host, or another project was put at
    /// its path. A user who chooses the host says that it is the right clone;
    /// Tempest, choosing it as this Mac is busy, does not.
    #[gpui_kit::test]
    fn a_changed_remote_goes_on_record_when_the_user_chose_the_host(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let (_scratch, view, cx) = super::super::test_support::app_on_repo(cx);
        let start = std::time::Instant::now();
        let (had, now) = ("git@example.test:team/app.git", "git@example.test:team/moved.git");
        let busy = Some("load 20.0 on 8 cores");
        view.update_in(cx, |app, window, cx| {
            for (because, cloned, on_record, then) in [
                (None, None, Some(had), now),
                (busy, None, Some(had), had),
                // With none on record there is nothing to go against, as for
                // a ticket.
                (busy, None, None, now),
                // One found where Tempest would clone has the right remote.
                (busy, Some(Cloned::Found), Some(had), now),
            ] {
                app.core.update(cx, |core, _| {
                    core.host_folders.repos.clear();
                    core.host_folders.add_repo(HostRepo {
                        machine: "box".into(),
                        path: "/r".into(),
                        name: "r".into(),
                        local_repo: Some("/here".into()),
                        origin: on_record.map(RemoteId::of_clone),
                        managed: true,
                    });
                });
                let (mut request, mut started) = task(listing(start, 0, &["/r", "/w/task"]));
                request.local_repo = Some("/here".into());
                request.because = because.map(str::to_owned);
                started.origin = Some(now.into());
                started.cloned = cloned;
                app.host_worktree_started(&request, started, window, cx);
                let there = app.core.read(cx).host_folders.repo_at("box", "/r").unwrap();
                assert_eq!(
                    there.origin,
                    Some(RemoteId::of_clone(then)),
                    "{because:?}, {cloned:?}, {on_record:?}"
                );
                // Whoever chose the host, Tempest did not make this one.
                assert_eq!(there.managed, on_record.is_none(), "{because:?}, {cloned:?}");
            }
        });
    }

    /// The host is lost once a worktree is made there: only that one is known
    /// to be there, and the others are not taken for gone.
    #[gpui_kit::test]
    fn a_worktree_made_as_its_host_is_lost_is_opened_beside_the_others(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let (_scratch, view, cx) = super::super::test_support::app_on_repo(cx);
        let start = std::time::Instant::now();
        let (task, other) = ("ssh://box/w/task", "ssh://box/w/other");
        view.update_in(cx, |app, window, cx| {
            keep_repo(app, &listing(start, 0, &["/r", "/w/other"]), window, cx);
            app.select_worktree(other, window, cx);
            let only_it = listing(start, 2, &["/w/task"]);
            task_is_made(app, only_it, Some("connection lost"), window, cx);
            assert_eq!(app.selected.as_deref(), Some(task));
            let core = app.core.read(cx);
            for path in [task, other] {
                assert!(core.host_folders.find(path).is_some(), "{path} is in the sidebar");
                assert!(core.trees.contains_key(path), "{path} has its panes");
            }
            let said = app.notice.as_deref().unwrap_or_default();
            assert!(said.contains("could not list them: connection lost"), "{said}");
        });
    }

    /// The issues of worktrees, from JSON as in `issue-links.json`.
    fn links_from(json: serde_json::Value) -> super::super::worktree_links::IssueLinks {
        serde_json::from_value::<BTreeMap<_, _>>(json).unwrap().into()
    }

    /// Tempest makes a worktree where one of another repository was, before the
    /// regular check has found that one gone.
    #[gpui_kit::test]
    fn a_worktree_made_where_another_repository_had_one_is_its_own(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let (_scratch, view, cx) = super::super::test_support::app_on_repo(cx);
        let start = std::time::Instant::now();
        let task = "ssh://box/w/task";
        for list_error in [None, Some("connection lost")] {
            view.update_in(cx, |app, window, cx| {
                app.core.update(cx, |core, _| {
                    core.host_folders = Default::default();
                    let repo = serde_json::json!({ "machine": "box", "path": "/a", "name": "a" });
                    core.host_folders.add_repo(serde_json::from_value(repo).unwrap());
                    let theirs = listing(start, 0, &["/a", "/w/task"]);
                    core.host_folders.add_listed("box", "/a", &theirs);
                    let link = serde_json::json!({ task: {
                        "source": "linear", "number": 1, "title": "A bug", "identifier": "TEM-1",
                        "url": "https://linear.app/tempest-rs/issue/TEM-1",
                    } });
                    core.issue_links = links_from(link);
                });
                task_is_made(app, listing(start, 2, &["/r", "/w/task"]), list_error, window, cx);
                let core = app.core.read(cx);
                let folder = core.host_folders.find(task).expect("it is in the sidebar");
                assert_eq!(folder.repo.as_deref(), Some("/r"), "{list_error:?}");
                assert!(core.issue_links.is_empty(), "{list_error:?}");
            });
        }
    }

    /// What the host lists once a worktree is made there is all it has: one
    /// that was deleted there meanwhile is closed, once git says so again.
    #[gpui_kit::test]
    fn a_worktree_gone_from_its_host_is_closed_after_another_is_made(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let (_scratch, view, cx) = super::super::test_support::app_on_repo(cx);
        let start = std::time::Instant::now();
        view.update_in(cx, |app, window, cx| {
            keep_repo(app, &listing(start, 0, &["/r", "/w/old", "/w/other"]), window, cx);
            for path in ["ssh://box/w/other", "ssh://box/w/old"] {
                app.select_worktree(path, window, cx);
            }
            let all = listing(start, 2, &["/r", "/w/other", "/w/task"]);
            task_is_made(app, all, None, window, cx);
            let old = "ssh://box/w/old".to_owned();
            assert!(app.core.read(cx).trees.contains_key(&old), "it may have been made again");
            let again = listing(start, 4, &["/r", "/w/other", "/w/task"]);
            app.apply_listed_worktrees("box", "/r", &again, &[old], window, cx);
            assert_eq!(app.selected.as_deref(), Some("ssh://box/w/task"));
            let core = app.core.read(cx);
            for (path, there) in [("old", false), ("other", true), ("task", true)] {
                let path = format!("ssh://box/w/{path}");
                assert_eq!(core.host_folders.find(&path).is_some(), there, "{path} in the sidebar");
                assert_eq!(core.trees.contains_key(&path), there, "the panes of {path}");
            }
            assert_eq!(app.notice.as_deref(), None);
        });
    }

    /// A worktree is deleted on its host and made again at the same path,
    /// while an answer from between the two is still to be used.
    #[gpui_kit::test]
    fn a_worktree_made_again_outlives_an_answer_without_it(cx: &mut gpui_kit::TestAppContext) {
        let (_scratch, view, cx) = super::super::test_support::app_on_repo(cx);
        let start = std::time::Instant::now();
        let task = "ssh://box/w/task";
        let is_open = |app: &AppView, cx: &App| {
            let core = app.core.read(cx);
            core.host_folders.find(task).is_some() && core.trees.contains_key(task)
        };
        view.update_in(cx, |app, window, cx| {
            keep_repo(app, &listing(start, 0, &["/r", "/w/task"]), window, cx);
            let without_it = listing(start, 2, &["/r"]);
            task_is_made(app, listing(start, 4, &["/r", "/w/task"]), None, window, cx);
            assert_eq!(app.selected.as_deref(), Some(task));
            assert!(is_open(app, cx));

            let gone = [task.to_owned()];
            app.apply_listed_worktrees("box", "/r", &without_it, &gone, window, cx);
            assert_eq!(app.selected.as_deref(), Some(task));
            assert!(is_open(app, cx), "it is still in the sidebar, with its panes");

            // Once it is gone, the next answer closes it.
            app.apply_listed_worktrees("box", "/r", &listing(start, 6, &["/r"]), &gone, window, cx);
            assert_ne!(app.selected.as_deref(), Some(task));
            let core = app.core.read(cx);
            assert!(core.host_folders.find(task).is_none() && !core.trees.contains_key(task));
        });
    }

    /// A worktree is deleted on its host and made again at the same path, and
    /// an answer from between the two is used before Tempest knows of the new
    /// one: while its prepare script runs, or when it was made there by hand.
    /// What was open in the first stays open.
    #[gpui_kit::test]
    fn an_outdated_answer_leaves_the_tabs_of_a_worktree_being_made_again(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::super::test_support::{eventually, git};
        use crate::host_fs::test_support::ScratchHost;

        let Some(host) = ScratchHost::start_with_isolated_home("ag") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let far_home = host.far_home.as_ref().unwrap().path().canonicalize().unwrap();
        let (scratch, view, cx) = super::super::test_support::app_on_repo(cx);
        let there = far_home.join("app");
        let main = there.display().to_string();
        git(&scratch.repo, &["clone", "-q", ".", &main]);
        // What git is asked for there is written down.
        let asked = far_home.join("asked");
        let config = format!("[trace2]\n\teventTarget = {}\n", asked.display());
        std::fs::write(far_home.join(".gitconfig"), config).unwrap();
        let times_asked = || {
            let asked = std::fs::read_to_string(&asked).unwrap();
            // A line that git is still writing is none yet.
            let events = asked.lines().filter_map(|line| serde_json::from_str(line).ok());
            events
                .filter(|event: &serde_json::Value| {
                    event["event"] == "cmd_name" && event["name"] == "worktree"
                })
                .count()
        };
        let machines = host.client.machines().unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host = Some(SessionHost::from_client(host.client.clone()));
                core.machines = machines;
            })
        });
        let folder = host_worktrees::worktree_dest(&far_home.display().to_string(), &main, "task");
        let task = format!("ssh://box{folder}");
        let request = HostWorktreeRequest {
            machine: "box".into(),
            repo: Some(main.clone()),
            local_repo: None,
            name: "task".into(),
            branch: None,
            use_existing_branch: false,
            start_from: None,
            because: None,
            reservation: None,
        };
        let runner = || HcRunner {
            host: SessionHost::from_client(host.client.clone()),
            machine: "box".into(),
        };

        // Made as New Worktree does, but on a thread of its own: the test's is
        // the app's, which goes on while the prepare script waits for `ready`.
        let ready = far_home.join("ready");
        let make_it = || {
            let start = StartHostWorktree {
                repo: Some(main.clone()),
                name: "task".into(),
                prepare_script: Some(format!(
                    "n=0; while [ ! -e '{}' ]; do n=$((n + 1)); [ $n -lt 400 ] || exit 1; \
                     sleep 0.05; done",
                    ready.display()
                )),
                ..Default::default()
            };
            let runner = runner();
            std::thread::spawn(move || host_worktrees::start_worktree(&runner, &start).unwrap())
        };
        let is_made = |started: StartedHostWorktree, cx: &mut gpui_kit::VisualTestContext| {
            assert_eq!(started.prepare_error, None);
            view.update_in(cx, |app, window, cx| {
                app.host_worktree_started(&request, started, window, cx);
                assert_eq!(app.selected.as_deref(), Some(task.as_str()));
            });
        };
        let is_deleted_there = || {
            git(&there, &["worktree", "remove", "--force", &folder]);
            git(&there, &["branch", "-q", "-D", "task"]);
            host_worktrees::list_worktrees(&runner(), &main).unwrap()
        };
        // The terminals open in it.
        let terminals = |cx: &mut gpui_kit::VisualTestContext| -> Vec<String> {
            view.read_with(cx, |app, cx| {
                let tree = app.core.read(cx).trees.get(&task);
                let panes = tree.map(|tree| tree.all_panes()).unwrap_or_default();
                let tabs = panes.iter().flat_map(|pane| pane.tabs.iter());
                tabs.filter_map(|tab| tab.terminal_id.clone()).collect()
            })
        };
        let use_answer = |answer: &HostListing, cx: &mut gpui_kit::VisualTestContext| {
            let used = std::time::Instant::now();
            view.update_in(cx, |app, window, cx| {
                app.apply_listed_worktrees("box", &main, answer, &[], window, cx);
            });
            used
        };
        let is_listed_after = |used: std::time::Instant, cx: &mut gpui_kit::VisualTestContext| {
            eventually(cx, "git lists it when asked again", |cx| {
                view.read_with(cx, |app, cx| {
                    app.core.read(cx).host_folders.seen.get(&task).is_some_and(|seen| *seen > used)
                })
            });
        };

        std::fs::write(&ready, "").unwrap();
        is_made(make_it().join().unwrap(), cx);
        let mut opened = Vec::new();
        eventually(cx, "it has a terminal", |cx| {
            opened = terminals(cx);
            !opened.is_empty()
        });

        // 1. New Worktree is still preparing it.
        let outdated = is_deleted_there();
        std::fs::remove_file(&ready).unwrap();
        let making = make_it();
        eventually(cx, "it is there again", |_| there.join(&folder).join("notes.txt").exists());
        let used = use_answer(&outdated, cx);
        is_listed_after(used, cx);
        assert!(!making.is_finished(), "it is still being prepared");
        assert_eq!(terminals(cx), opened);
        std::fs::write(&ready, "").unwrap();
        is_made(making.join().unwrap(), cx);
        assert_eq!(terminals(cx), opened);

        // 2. It was made there by hand, and no answer has listed it yet. Two
        //    that lack it are used at once: git is asked again only once.
        let outdated = is_deleted_there();
        git(&there, &["worktree", "add", "-q", "-b", "task", &folder]);
        let before = times_asked();
        use_answer(&outdated, cx);
        let used = use_answer(&outdated, cx);
        is_listed_after(used, cx);
        assert_eq!(terminals(cx), opened);
        assert_eq!(times_asked() - before, 1);

        // Gone for good: git is asked again, and it is closed. That is up to
        // another window if the one that asked is closed before the answer.
        view.update_in(cx, |app, window, cx| app.run_command("window.new", window, cx));
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "a second window opened", |cx| {
            core.read_with(cx, |core, _| core.windows.len() == 2)
        });
        let gone = is_deleted_there();
        view.update_in(cx, |app, window, cx| {
            app.apply_listed_worktrees("box", &main, &gone, &[], window, cx);
            window.remove_window();
        });
        eventually(cx, "it leaves the sidebar", |cx| {
            core.read_with(cx, |core, _| core.host_folders.find(&task).is_none())
        });
        assert_eq!(terminals(cx), Vec::<String>::new());
    }

    /// A worktree is deleted on its host, and another made at the same path from
    /// another repository, which the first one's git knows nothing of. What was
    /// open in it stays open, and it is shown with the repository it is of now.
    #[gpui_kit::test]
    fn a_worktree_made_again_from_another_repository_keeps_its_tabs(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::super::test_support::{app_on_repo, eventually, git};
        use crate::host_fs::test_support::ScratchHost;
        use std::os::unix::fs::PermissionsExt as _;

        let Some(host) = ScratchHost::start_with_isolated_home("ot") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let far_home = host.far_home.as_ref().unwrap().path().canonicalize().unwrap();
        let (scratch, view, cx) = app_on_repo(cx);
        let there = |name: &str| far_home.join(name).display().to_string();
        let (a, b, bare) = (there("a"), there("b"), there("bare.git"));
        for clone in [&a, &b] {
            git(&scratch.repo, &["clone", "-q", ".", clone]);
        }
        git(&scratch.repo, &["clone", "-q", "--bare", ".", &bare]);
        // `/b` is the same project as the repository here.
        let address = "git@example.test:team/app.git";
        git(&scratch.repo, &["remote", "add", "origin", address]);
        git(&far_home.join("b"), &["remote", "set-url", "origin", address]);
        let above = far_home.join("w");
        std::fs::create_dir(&above).unwrap();
        let folder = there("w/task");
        let task = format!("ssh://box{folder}");
        let make = |repo: &str| {
            git(repo.as_ref(), &["worktree", "add", "-q", "-B", "task", &folder]);
        };
        let delete = |repo: &str| git(repo.as_ref(), &["worktree", "remove", "--force", &folder]);

        make(&a);
        let machines = host.client.machines().unwrap();
        let runner =
            HcRunner { host: SessionHost::from_client(host.client.clone()), machine: "box".into() };
        let list = |repo: &str| host_worktrees::list_worktrees(&runner, repo).unwrap();
        let first = list(&a);
        let local = view.update_in(cx, |app, window, cx| {
            let local = app.core.update(cx, |core, _| {
                core.host = Some(SessionHost::from_client(host.client.clone()));
                core.machines = machines;
                let kept = serde_json::json!({ "machine": "box", "path": a, "name": "a" });
                core.host_folders.add_repo(serde_json::from_value(kept).unwrap());
                core.repos[0].path.clone()
            });
            app.apply_listed_worktrees("box", &a, &first, &[], window, cx);
            app.select_worktree(&task, window, cx);
            local
        });
        let terminals = |cx: &mut gpui_kit::VisualTestContext| -> Vec<String> {
            view.read_with(cx, |app, cx| {
                let tree = app.core.read(cx).trees.get(&task);
                let panes = tree.map(|tree| tree.all_panes()).unwrap_or_default();
                let tabs = panes.iter().flat_map(|pane| pane.tabs.iter());
                tabs.filter_map(|tab| tab.terminal_id.clone()).collect()
            })
        };
        let mut opened = Vec::new();
        eventually(cx, "it has a terminal", |cx| {
            opened = terminals(cx);
            !opened.is_empty()
        });
        // Only this repository is asked, as after a worktree of it was made. The
        // answer is used, and git asked again, until nothing is in doubt.
        let use_list_of = |repo: &str, cx: &mut gpui_kit::VisualTestContext| {
            let listed = list(repo);
            view.update_in(cx, |app, window, cx| {
                app.apply_listed_worktrees("box", repo, &listed, &[], window, cx);
                let in_doubt = &app.core.read(cx).host_worktrees_in_doubt;
                assert!(in_doubt.contains(&task), "{repo} does not list it");
            });
            eventually(cx, "the host was asked again", |cx| {
                view.read_with(cx, |app, cx| app.core.read(cx).host_worktrees_in_doubt.is_empty())
            });
        };
        // The repository it is shown with, or none for a plain folder.
        let shown_with = |cx: &mut gpui_kit::VisualTestContext| -> Option<String> {
            view.read_with(cx, |app, cx| {
                assert_eq!(app.selected.as_deref(), Some(task.as_str()));
                let folders = &app.core.read(cx).host_folders;
                folders.find(&task).expect("it is in the sidebar").repo.clone()
            })
        };

        // The issue and the pull request of the worktree that is there.
        let core = view.read_with(cx, |app, _| app.core.clone());
        let paths = core.read_with(cx, |core, _| core.paths.clone());
        eventually(cx, "what is saved was read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });
        let pull = "https://github.com/o/r/pull/51";
        let is_for = |cx: &mut gpui_kit::VisualTestContext| {
            let links = serde_json::json!({ &task: {
                "source": "linear",
                "number": 17,
                "title": "A bug",
                "url": "https://linear.app/tempest-rs/issue/TEM-17",
                "identifier": "TEM-17",
            } });
            std::fs::write(paths.issue_links_file(), links.to_string()).unwrap();
            core.update(cx, |core, _| {
                core.issue_links = links_from(links);
                core.discovered_branch_heads.insert(task.clone(), Some("task".into()));
                let watch = core.pr_watch.entry(pull);
                watch.auto_archive = true;
                watch.worktree_path = Some(task.clone());
            });
            // Saved with its tabs as well, once those are.
            eventually(cx, "its pull request is saved with its tabs", |cx| {
                core.update(cx, |core, cx| {
                    let open = serde_json::json!({ "prURL": pull });
                    core.remember_pr(&task, serde_json::from_value(open).unwrap(), cx);
                    core.session.as_ref().is_some_and(|session| session.pr_state(&task).is_some())
                })
            });
        };
        // Whether they still are what the one there now is for: all or none.
        let is_still_for = |cx: &mut gpui_kit::VisualTestContext| {
            let (issue, found, open, watch) = core.read_with(cx, |core, _| {
                (
                    core.issue_links.contains_key(&task),
                    core.discovered_branch_heads.contains_key(&task),
                    core.worktree_pr_state(&task).is_some(),
                    core.pr_watch.get(pull),
                )
            });
            let watched = [watch.auto_archive, watch.worktree_path.is_some()];
            assert_eq!((found, open, watched), (issue, issue, [issue; 2]));
            eventually(cx, "the same is saved", |_| {
                let saved = std::fs::read_to_string(paths.issue_links_file()).unwrap();
                saved.contains(&format!("{task:?}")) == issue
            });
            issue
        };
        is_for(cx);

        // 1. From one that is not in the sidebar. It is from then on, with the
        //    repository here that has its remote.
        delete(&a);
        make(&b);
        use_list_of(&a, cx);
        assert_eq!(shown_with(cx), Some(b.clone()));
        assert_eq!(terminals(cx), opened);
        view.read_with(cx, |app, cx| {
            let kept = app.core.read(cx).host_folders.repo_at("box", &b).expect("it is kept");
            assert_eq!((kept.name.as_str(), kept.managed), ("b", false));
            assert_eq!(kept.local_repo.as_deref(), Some(local.as_str()));
        });
        assert!(!is_still_for(cx));
        let saved = paths.root().join("hosts.json");
        eventually(cx, "that is saved", |_| {
            std::fs::read_to_string(&saved).is_ok_and(|saved| saved.contains(&format!("{b:?}")))
        });

        // 2. From one that is in the sidebar, but was not asked.
        is_for(cx);
        delete(&b);
        make(&a);
        use_list_of(&b, cx);
        assert_eq!(shown_with(cx), Some(a.clone()));
        assert_eq!(terminals(cx), opened);
        assert!(!is_still_for(cx));

        //    So it is in the regular check, which asks both, whichever is first.
        for (from, to) in [(&a, &b), (&b, &a)] {
            is_for(cx);
            delete(from);
            make(to);
            view.update_in(cx, |app, window, cx| app.sync_host_repos("box", false, window, cx));
            eventually(cx, "it is the other one's", |cx| shown_with(cx).as_ref() == Some(to));
            assert_eq!(terminals(cx), opened);
            assert!(!is_still_for(cx));
        }

        //    Git goes on listing a locked one whose folder is gone. That is left
        //    out, and does not take the place, the ticket or the pull request of
        //    the one there.
        delete(&a);
        make(&b);
        git(b.as_ref(), &["worktree", "lock", &folder]);
        std::fs::remove_dir_all(&folder).unwrap();
        make(&a);
        is_for(cx);
        for _ in 0..2 {
            let listed = list(&b);
            assert!(listed.worktrees.iter().all(|worktree| worktree.path != folder));
            view.update_in(cx, |app, window, cx| {
                app.apply_listed_worktrees("box", &b, &listed, &[], window, cx);
                assert!(app.core.read(cx).host_worktrees_in_doubt.is_empty());
            });
            assert_eq!(shown_with(cx), Some(a.clone()));
            assert!(is_still_for(cx));
        }
        assert_eq!(terminals(cx), opened);
        git(b.as_ref(), &["worktree", "unlock", &folder]);
        std::fs::remove_dir_all(far_home.join("b/.git/worktrees/task")).unwrap();

        //    A clone that is moved, and added by its new path, takes along its
        //    worktree, which is still for the same ticket and pull request.
        let moved = there("moved");
        core.update(cx, |core, _| {
            let kept = serde_json::json!({ "machine": "box", "path": moved, "name": "moved" });
            core.host_folders.add_repo(serde_json::from_value(kept).unwrap());
        });
        for (from, to) in [(&a, &moved), (&moved, &a)] {
            std::fs::rename(from, to).unwrap();
            git(to.as_ref(), &["worktree", "repair", &folder]);
            use_list_of(to, cx);
            assert_eq!(shown_with(cx).as_ref(), Some(to));
            assert!(is_still_for(cx));
        }
        core.update(cx, |core, _| core.host_folders.remove_repo("box", &moved));

        // 3. The host cannot tell what is there: nothing is closed, and it is
        //    not asked over and over.
        let mode = |mode| {
            let allowed = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(&above, allowed).unwrap();
        };
        is_for(cx);
        mode(0o000);
        use_list_of(&a, cx);
        mode(0o755);
        assert_eq!(shown_with(cx), Some(a.clone()));
        assert_eq!(terminals(cx), opened);
        assert!(is_still_for(cx));

        // 4. From a bare one, which is not shown as a repository.
        delete(&a);
        make(&bare);
        use_list_of(&a, cx);
        assert_eq!(shown_with(cx), None);
        assert_eq!(terminals(cx), opened);
        assert!(!is_still_for(cx));

        // 5. Its repository's again, then gone for good: it is closed.
        delete(&bare);
        make(&a);
        let again = list(&a);
        view.update_in(cx, |app, window, cx| {
            app.apply_listed_worktrees("box", &a, &again, &[], window, cx);
        });
        assert_eq!(shown_with(cx), Some(a.clone()));
        delete(&a);
        use_list_of(&a, cx);
        assert_eq!(terminals(cx), Vec::<String>::new());
        view.read_with(cx, |app, cx| {
            let folders = &app.core.read(cx).host_folders;
            assert!(folders.find(&task).is_none());
            assert_eq!(folders.repos.len(), 2);
        });
    }

    /// The folder above a worktree is moved on its host, and a link left in its
    /// place: git lists the worktree by another path from then on. It stays the
    /// one that is in the sidebar, with its tabs, whichever repository it is
    /// made again from.
    #[gpui_kit::test]
    fn a_worktree_below_a_moved_folder_keeps_its_tabs(cx: &mut gpui_kit::TestAppContext) {
        use super::super::test_support::{app_on_repo, eventually, git};
        use crate::host_fs::test_support::ScratchHost;

        let Some(host) = ScratchHost::start_with_isolated_home("mv") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let far_home = host.far_home.as_ref().unwrap().path().canonicalize().unwrap();
        let (scratch, view, cx) = app_on_repo(cx);
        let there = |name: &str| far_home.join(name).display().to_string();
        let (a, b) = (there("a"), there("b"));
        for clone in [&a, &b] {
            git(&scratch.repo, &["clone", "-q", ".", clone]);
        }
        let (folder, by_git) = (there("work/task"), there("data/work/task"));
        let task = format!("ssh://box{folder}");
        git(a.as_ref(), &["worktree", "add", "-q", "-b", "task", &folder]);

        let machines = host.client.machines().unwrap();
        let runner =
            HcRunner { host: SessionHost::from_client(host.client.clone()), machine: "box".into() };
        let list = |repo: &str| host_worktrees::list_worktrees(&runner, repo).unwrap();
        let first = list(&a);
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.host = Some(SessionHost::from_client(host.client.clone()));
                core.machines = machines;
                let kept = serde_json::json!({ "machine": "box", "path": a, "name": "a" });
                core.host_folders.add_repo(serde_json::from_value(kept).unwrap());
            });
            app.apply_listed_worktrees("box", &a, &first, &[], window, cx);
            app.select_worktree(&task, window, cx);
        });
        let terminals = |cx: &mut gpui_kit::VisualTestContext| -> Vec<String> {
            view.read_with(cx, |app, cx| {
                let tree = app.core.read(cx).trees.get(&task);
                let panes = tree.map(|tree| tree.all_panes()).unwrap_or_default();
                let tabs = panes.iter().flat_map(|pane| pane.tabs.iter());
                tabs.filter_map(|tab| tab.terminal_id.clone()).collect()
            })
        };
        let mut opened = Vec::new();
        eventually(cx, "it has a terminal", |cx| {
            opened = terminals(cx);
            !opened.is_empty()
        });
        // The worktrees in the sidebar, each with its repository.
        let shown = |cx: &mut gpui_kit::VisualTestContext| -> Vec<(String, Option<String>)> {
            view.read_with(cx, |app, cx| {
                let folders = app.core.read(cx).host_folders.of("box");
                let worktrees = folders.filter(|folder| !folder.is_main_checkout());
                worktrees.map(|f| (f.path.clone(), f.repo.clone())).collect()
            })
        };
        let of = |repo: &str| vec![(folder.clone(), Some(repo.to_owned()))];

        // 1. It is repaired where it is now, and the host is synced.
        std::fs::create_dir(far_home.join("data")).unwrap();
        std::fs::rename(far_home.join("work"), far_home.join("data/work")).unwrap();
        std::os::unix::fs::symlink("data/work", far_home.join("work")).unwrap();
        git(a.as_ref(), &["worktree", "repair", &by_git]);
        assert!(list(&a).worktrees.iter().any(|worktree| worktree.path == by_git));
        view.update_in(cx, |app, window, cx| app.sync_host_repos("box", false, window, cx));
        eventually(cx, "the host has answered", |cx| {
            view.read_with(cx, |app, cx| !app.core.read(cx).host_folders.linked.is_empty())
        });
        assert_eq!(shown(cx), of(&a));
        assert_eq!(terminals(cx), opened);

        // As when the first answer after that is one that does not tell of the
        // link, such as after another worktree was made.
        let other = there("data/work/other");
        git(a.as_ref(), &["worktree", "add", "-q", "-b", "other", &other]);
        let untold = list(&a);
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| core.host_folders.linked.clear());
            app.apply_listed_worktrees("box", &a, &untold, &[], window, cx);
        });
        let with_other = [of(&a), vec![(other.clone(), Some(a.clone()))]].concat();
        eventually(cx, "there is no second one", |cx| shown(cx) == with_other);
        assert_eq!(terminals(cx), opened);
        // Nor when the other one is gone.
        git(a.as_ref(), &["worktree", "remove", "--force", &other]);
        view.update_in(cx, |app, window, cx| app.sync_host_repos("box", false, window, cx));
        eventually(cx, "the other one is closed", |cx| shown(cx) == of(&a));
        assert_eq!(terminals(cx), opened);

        // Adding it by git's path goes to the one that is there.
        view.update_in(cx, |app, window, cx| {
            app.select_worktree(&format!("ssh://box{a}"), window, cx);
            app.open_add_host_folder("box", window, cx);
            app.submit_add_host_folder("box".into(), by_git.clone(), window, cx);
        });
        eventually(cx, "the worktree is gone to", |cx| {
            view.read_with(cx, |app, _| app.selected.as_deref() == Some(task.as_str()))
        });
        assert_eq!(shown(cx), of(&a));

        // 2. It is deleted by hand, which leaves the first one's record of it, and
        //    made again from a repository that is not in the sidebar. The ticket
        //    is not that one's.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.issue_links = links_from(serde_json::json!({ &task: {
                    "source": "linear",
                    "number": 17,
                    "title": "A bug",
                    "url": "https://linear.app/tempest-rs/issue/TEM-17",
                    "identifier": "TEM-17",
                } }));
            })
        });
        std::fs::remove_dir_all(&by_git).unwrap();
        git(b.as_ref(), &["worktree", "add", "-q", "-b", "task", &by_git]);
        view.update_in(cx, |app, window, cx| app.sync_host_repos("box", false, window, cx));
        eventually(cx, "it is shown with that one", |cx| shown(cx) == of(&b));
        view.read_with(cx, |app, cx| {
            assert!(!app.core.read(cx).issue_links.contains_key(&task));
        });
        assert_eq!(terminals(cx), opened);

        // 3. And from the first again, when both are.
        git(b.as_ref(), &["worktree", "remove", "--force", &by_git]);
        git(a.as_ref(), &["worktree", "prune"]);
        git(a.as_ref(), &["worktree", "add", "-q", "-B", "task", &by_git]);
        view.update_in(cx, |app, window, cx| app.sync_host_repos("box", false, window, cx));
        eventually(cx, "it is shown with the first", |cx| shown(cx) == of(&a));
        assert_eq!(terminals(cx), opened);

        // 4. Gone for good: it is closed.
        git(a.as_ref(), &["worktree", "remove", "--force", &by_git]);
        view.update_in(cx, |app, window, cx| app.sync_host_repos("box", false, window, cx));
        eventually(cx, "it leaves the sidebar", |cx| shown(cx).is_empty());
        assert_eq!(terminals(cx), Vec::<String>::new());
    }

    /// `box`, connected, and `vps`, which is not; both take new worktrees.
    fn two_hosts(view: &gpui_kit::Entity<AppView>, cx: &mut gpui_kit::VisualTestContext) {
        let machine = |name: &str, state: &str| {
            let machine = serde_json::json!({ "name": name, "target": name, "state": state });
            serde_json::from_value(machine).unwrap()
        };
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                let machines = vec![machine("box", "connected"), machine("vps", "unreachable")];
                core.apply_machines_update(machines, cx);
                core.machines_verified = true;
                core.host_folders.set_takes_work("box", true);
                core.host_folders.set_takes_work("vps", true);
            });
        });
    }

    /// Open New Worktree with `measured` as what it measured, before the
    /// reservations now on file.
    fn open_measured(
        view: &gpui_kit::Entity<AppView>,
        measured: Snapshot,
        cx: &mut gpui_kit::VisualTestContext,
    ) {
        view.update_in(cx, |app, window, cx| {
            let repo = app.core.read(cx).repos[0].id.clone();
            app.open_new_worktree(&repo, window, cx);
            let Some(DialogState { dialog: Dialog::New { from, .. }, .. }) = &mut app.dialog else {
                panic!("the New Worktree dialog is open");
            };
            let measured = Measured::new(&app.core.read(cx).paths, measured);
            from.place.as_mut().unwrap().measured = Some(Box::new(measured));
        });
    }

    /// What Automatic comes to in the New Worktree dialog that is open, for a
    /// repository that allows any host, and what the dialog says of it.
    fn automatic(
        view: &gpui_kit::Entity<AppView>,
        cx: &mut gpui_kit::VisualTestContext,
    ) -> (Option<String>, String) {
        view.read_with(cx, |app, cx| {
            let Some(DialogState { dialog: Dialog::New { from, .. }, .. }) = &app.dialog else {
                panic!("the New Worktree dialog is open");
            };
            let state = from.place.as_ref().unwrap();
            let chosen = app.chosen_placement(state, cx);
            let allowed = AutomaticHosts::default();
            let takers = app.known_takers(&state.hosts, &allowed, cx);
            let hint = place_hint(state, &chosen, &allowed, takers);
            (chosen.machine().map(str::to_owned), hint)
        })
    }

    /// Submit the New Worktree dialog that is open: the worktree is made on this
    /// Mac.
    fn submitted_it_is_made_here(
        view: &gpui_kit::Entity<AppView>,
        cx: &mut gpui_kit::VisualTestContext,
    ) {
        cx.simulate_input("stays");
        cx.simulate_keystrokes("enter");
        is_made_here(view, cx);
    }

    /// The worktree `stays`, which was asked for, is made on this Mac.
    fn is_made_here(view: &gpui_kit::Entity<AppView>, cx: &mut gpui_kit::VisualTestContext) {
        super::super::test_support::eventually(cx, "the worktree is made on this Mac", |cx| {
            view.read_with(cx, |app, _| {
                if let Some(DialogState { error: Some(error), .. }) = &app.dialog {
                    panic!("the dialog failed: {error}");
                }
                app.dialog.is_none()
                    && app.selected.as_deref().is_some_and(|path| path.ends_with("/stays"))
            })
        });
        view.read_with(cx, |app, _| {
            assert!(!hosts::is_host_path(app.selected.as_deref().unwrap()));
        });
    }

    /// Automatic in New Worktree goes by the settings of the repository, as they
    /// are when it is decided.
    #[gpui_kit::test]
    fn automatic_only_uses_the_hosts_the_repository_allows(cx: &mut gpui_kit::TestAppContext) {
        use super::super::test_support::app_on_repo_in_root;

        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        two_hosts(&view, cx);
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        open_measured(&view, measured(load(40.0, 4), load(0.1, 4)), cx);
        let chosen = |mode, hosts: &[&str], cx: &mut gpui_kit::VisualTestContext| {
            let hosts = hosts.iter().map(|host| (*host).to_owned()).collect();
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, _| {
                    core.repo_settings.entry(repo.path.clone()).or_default().automatic_hosts =
                        Some(AutomaticHosts { mode, hosts });
                });
                let Some(DialogState { dialog: Dialog::New { from, .. }, .. }) = &app.dialog else {
                    panic!("the New Worktree dialog is open");
                };
                let chosen = app.chosen_placement(from.place.as_ref().unwrap(), cx);
                chosen.machine().map(str::to_owned)
            })
        };
        assert_eq!(chosen(AutomaticHostsMode::Any, &[], cx).as_deref(), Some("box"));
        assert_eq!(chosen(AutomaticHostsMode::Selected, &["box"], cx).as_deref(), Some("box"));
        assert_eq!(chosen(AutomaticHostsMode::Selected, &["vps"], cx), None);
        assert_eq!(chosen(AutomaticHostsMode::ThisMac, &[], cx), None);

        // Submitted like that, it is made here though this Mac is busy.
        submitted_it_is_made_here(&view, cx);
    }

    /// The hosts are measured when New Worktree opens. One that disconnects
    /// after that is not chosen by Automatic.
    #[gpui_kit::test]
    fn automatic_passes_over_a_host_that_disconnected(cx: &mut gpui_kit::TestAppContext) {
        use super::super::test_support::app_on_repo_in_root;

        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        two_hosts(&view, cx);
        let connected = |names: &[&str], cx: &mut gpui_kit::VisualTestContext| {
            view.update(cx, |app, cx| {
                let mut machines = app.core.read(cx).machines.clone();
                for machine in &mut machines {
                    let is_up = names.contains(&machine.name.as_str());
                    machine.state = if is_up { "connected" } else { "unreachable" }.to_owned();
                }
                app.apply_machines_update(machines, None, cx);
            });
            cx.run_until_parked();
        };
        connected(&["box", "vps"], cx);
        // `box` has more room than `vps`.
        let mut both = measured(load(40.0, 4), load(0.1, 4));
        let vps =
            Candidate { machine: "vps".into(), load: Some(load(2.0, 4)), ..both.hosts[0].clone() };
        both.hosts.push(vps);
        open_measured(&view, both, cx);
        assert_eq!(automatic(&view, cx).0.as_deref(), Some("box"));
        connected(&["vps"], cx);
        let (machine, _) = automatic(&view, cx);
        assert_eq!(machine.as_deref(), Some("vps"), "the other one that is connected");
        connected(&[], cx);
        let (machine, hint) = automatic(&view, cx);
        assert_eq!(machine, None);
        assert!(hint.contains("None of the hosts above is connected and takes"), "{hint}");

        // Submitted like that, it is made here though this Mac is busy.
        submitted_it_is_made_here(&view, cx);
    }

    /// While herdr-core does not say which hosts are connected, Automatic goes by
    /// its last answer for a few seconds, and then chooses none.
    #[gpui_kit::test]
    fn automatic_chooses_no_host_once_herdr_core_stops_answering(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::super::AppCore;
        use super::super::test_support::{app_on_repo_in_root, core_that_is_up};

        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        two_hosts(&view, cx);
        open_measured(&view, measured(load(40.0, 4), load(0.1, 4)), cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        // Long enough for another look, and twice is too long without an answer.
        let wait = |cx: &mut gpui_kit::VisualTestContext| {
            cx.executor().advance_clock(AppCore::MACHINES_RECENT_FOR / 2);
            cx.run_until_parked();
        };
        let unknown = "herdr-core is not answering, so Tempest cannot tell which hosts";

        // The connection stays up, but each look fails from now on. One that does
        // makes no difference.
        let (up, _open) = core_that_is_up();
        core.update(cx, |core, _| core.host = Some(up));
        let look_fails = |cx: &mut gpui_kit::VisualTestContext| {
            core.update(cx, |core, cx| {
                let late = tempest_hc::HcError::Timeout("machine.list".into());
                core.take_polled_machines(core.host_generation, Err(late), cx);
            });
        };
        wait(cx);
        look_fails(cx);
        core.read_with(cx, |core, _| assert!(!core.machines_verified, "the look failed"));
        let (machine, hint) = automatic(&view, cx);
        assert_eq!(machine.as_deref(), Some("box"));
        assert!(hint.ends_with("so it is made on box."), "{hint}");

        // Going on like that, nobody knows whether `box` is still connected, and
        // the dialog is drawn again to say so.
        let redrawn = std::rc::Rc::new(std::cell::Cell::new(false));
        let on_redraw = redrawn.clone();
        cx.update(|_, cx| cx.observe(&core, move |_, _| on_redraw.set(true)).detach());
        look_fails(cx);
        wait(cx);
        assert!(redrawn.get());
        let (machine, hint) = automatic(&view, cx);
        assert_eq!(machine, None);
        assert!(hint.contains(unknown), "{hint}");

        // One that takes no work would not be chosen anyway.
        let takes_work = |takes: bool, cx: &mut gpui_kit::VisualTestContext| {
            core.update(cx, |core, _| {
                core.host_folders.set_takes_work("box", takes);
            });
        };
        takes_work(false, cx);
        let (_, hint) = automatic(&view, cx);
        assert!(hint.contains("None of the hosts above is connected and takes"), "{hint}");
        takes_work(true, cx);

        // It answers again, with what it said before.
        core.update(cx, |core, cx| core.apply_machines_update(core.machines.clone(), cx));
        assert_eq!(automatic(&view, cx).0.as_deref(), Some("box"));

        // A look that finds the connection gone is not one that failed, even if
        // it is the first to.
        core.update(cx, |core, cx| {
            let gone = Err(tempest_hc::HcError::Disconnected);
            core.take_polled_machines(core.host_generation, gone, cx);
            assert!(core.host.as_ref().unwrap().is_connected());
        });
        let (machine, hint) = automatic(&view, cx);
        assert_eq!(machine, None);
        assert!(hint.contains(unknown), "{hint}");
        core.update(cx, |core, cx| core.apply_machines_update(core.machines.clone(), cx));
        assert_eq!(automatic(&view, cx).0.as_deref(), Some("box"));

        // Without a herdr-core there is nothing to wait for.
        core.update(cx, |core, cx| {
            core.host = None;
            core.watch_machines(cx);
        });
        cx.run_until_parked();
        let (machine, hint) = automatic(&view, cx);
        assert_eq!(machine, None);
        assert!(hint.contains(unknown), "{hint}");

        // Submitted like that, it is made here though this Mac is busy.
        submitted_it_is_made_here(&view, cx);
    }

    /// Once the connection to herdr-core is known to have ended, Automatic does
    /// not go by its last answer, however recent, nor by one handled after that.
    #[gpui_kit::test]
    fn automatic_chooses_no_host_once_herdr_core_is_lost(cx: &mut gpui_kit::TestAppContext) {
        use super::super::test_support::{app_on_repo_in_root, core_that_hung_up, core_that_is_up};

        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        two_hosts(&view, cx);
        open_measured(&view, measured(load(40.0, 4), load(0.1, 4)), cx);
        assert_eq!(automatic(&view, cx).0.as_deref(), Some("box"));
        let core = view.read_with(cx, |app, _| app.core.clone());

        // No time passes in this test: the last answer stays a recent one.
        core.update(cx, |core, cx| {
            core.host = Some(core_that_hung_up());
            // What it had still said is too late before Tempest has heard that
            // the connection ended.
            assert!(!core.reconnecting && core.machines_verified);
            core.take_polled_machines(core.host_generation, Ok(core.machines.clone()), cx);
            assert!(!core.machines_verified);
        });
        // Nor is what it said before gone by in that moment.
        let unknown = "herdr-core is not answering, so Tempest cannot tell which hosts";
        let is_unknown = |cx: &mut gpui_kit::VisualTestContext| {
            let (machine, hint) = automatic(&view, cx);
            assert_eq!(machine, None);
            assert!(hint.contains(unknown), "{hint}");
        };
        core.read_with(cx, |core, _| assert!(core.machines_recent.is_some()));
        is_unknown(cx);
        core.update(cx, |core, cx| core.watch_session_host(cx));
        cx.run_until_parked();
        core.read_with(cx, |core, _| assert!(core.reconnecting && core.machines_recent.is_none()));
        is_unknown(cx);

        // So it is once that one was given up, even if it is open, also when
        // another connection has taken its place.
        let (up, _open) = core_that_is_up();
        core.update(cx, |core, _| core.host = Some(up));
        let answered = |generation: u64, cx: &mut gpui_kit::VisualTestContext| {
            core.update(cx, |core, cx| {
                core.take_machines_answer(generation, Ok(core.machines.clone()), cx)
            })
        };
        let given_up = core.read_with(cx, |core, _| core.host_generation);
        assert!(!answered(given_up, cx));
        core.update(cx, |core, _| {
            core.host_generation += 1;
            core.reconnecting = false;
        });
        assert!(!answered(given_up, cx));
        assert_eq!(automatic(&view, cx).0, None);

        // Nor does it say anything of whether the new one answers.
        core.update(cx, |core, cx| {
            let lost = || Err(tempest_hc::HcError::Disconnected);
            core.machines_verified = true;
            core.take_polled_machines(given_up, Ok(core.machines.clone()), cx);
            core.take_polled_machines(given_up, lost(), cx);
            assert!(core.machines_verified);
            core.take_polled_machines(given_up + 1, lost(), cx);
            assert!(!core.machines_verified);
        });

        // The new one says again which are connected.
        assert!(answered(given_up + 1, cx));
        assert_eq!(automatic(&view, cx).0.as_deref(), Some("box"));

        // Submitted while it is lost, it is made here though this Mac is busy.
        core.update(cx, |core, cx| core.forget_machines_answer(cx));
        submitted_it_is_made_here(&view, cx);
    }

    /// Say of each of these machines whether there is a line to it.
    fn set_connected(
        view: &gpui_kit::Entity<AppView>,
        lines: &[(&str, bool)],
        cx: &mut gpui_kit::VisualTestContext,
    ) {
        view.update(cx, |app, cx| {
            let mut machines = app.core.read(cx).machines.clone();
            for (name, is_up) in lines {
                let machine = machines.iter_mut().find(|known| known.name == *name).unwrap();
                machine.state = if *is_up { "connected" } else { "unreachable" }.to_owned();
            }
            app.apply_machines_update(machines, None, cx);
        });
    }

    /// Submit the New Worktree dialog, with `machine` going out of reach while
    /// it is being decided where the worktree goes.
    fn submit_as_a_host_is_lost(
        view: &gpui_kit::Entity<AppView>,
        machine: &str,
        cx: &mut gpui_kit::VisualTestContext,
    ) {
        view.update_in(cx, |app, window, cx| {
            assert!(app.host_connected(machine, cx));
            app.submit_dialog(window, cx);
            // What decides runs in the background, which the test has yet to run.
            assert!(app.dialog.as_ref().is_some_and(|state| state.busy));
        });
        set_connected(view, &[(machine, false)], cx);
    }

    /// The machine and the worktree of each reservation on file.
    fn reservations(
        view: &gpui_kit::Entity<AppView>,
        cx: &mut gpui_kit::VisualTestContext,
    ) -> Vec<(Option<String>, Option<String>)> {
        let paths = view.read_with(cx, |app, cx| app.core.read(cx).paths.clone());
        let Ok(file) = std::fs::read(paths.root().join("placement-reservations.json")) else {
            return Vec::new();
        };
        let mut ledger: serde_json::Value = serde_json::from_slice(&file).unwrap();
        let entries: Vec<placement::Reservation> =
            serde_json::from_value(ledger["entries"].take()).unwrap();
        entries.into_iter().map(|entry| (entry.machine, entry.worktree)).collect()
    }

    /// A worktree placed not long ago, which no agent has opened in yet, counts as
    /// one agent on its machine: in what the dialog says, and when it is decided.
    #[gpui_kit::test]
    fn automatic_counts_a_reservation_on_file_once(cx: &mut gpui_kit::TestAppContext) {
        use super::super::test_support::app_on_repo_in_root;

        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        two_hosts(&view, cx);
        let paths = view.read_with(cx, |app, cx| app.core.read(cx).paths.clone());
        let on_box = Some("box".to_owned());
        // Where the one on file is, how many agents may work on a machine, this
        // Mac's load on 4 cores, and where the next worktree goes.
        for (on_file, most, here, goes) in [
            (Want::Host("box".into()), 2, 40.0, &on_box),
            (Want::Host("box".into()), 1, 40.0, &None),
            (Want::Here, 2, 0.1, &None),
            (Want::Here, 1, 0.1, &on_box),
        ] {
            let case = format!("{on_file:?} of {most}");
            let _ = std::fs::remove_file(paths.root().join("placement-reservations.json"));
            placement::place(&paths, &Snapshot::default(), &on_file);
            let mut machines = measured(load(here, 4), load(0.1, 4));
            machines.local_limits.as_mut().unwrap().max_working_agents = Some(most);
            machines.hosts[0].limits.max_working_agents = Some(most);
            open_measured(&view, machines, cx);
            assert_eq!(automatic(&view, cx).0, *goes, "{case}: the dialog");

            cx.simulate_input("next");
            view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
            // One task at a time: the choice is on file, and has yet to be
            // looked at.
            while reservations(&view, cx).len() < 2 {
                assert!(cx.executor().tick(), "{case}: nothing is decided");
            }
            assert_eq!(reservations(&view, cx)[1].0, *goes, "{case}: decided");
            // Nothing is made for a dialog that was closed.
            view.update_in(cx, |app, window, cx| app.close_dialog(window, cx));
            cx.run_until_parked();
        }
    }

    /// A host that Automatic chose and that disconnects before anything is
    /// started there is not an error: it is decided again without it.
    #[gpui_kit::test]
    fn automatic_decides_again_when_its_host_is_lost_meanwhile(cx: &mut gpui_kit::TestAppContext) {
        use super::super::test_support::{app_on_repo_in_root, eventually};

        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        two_hosts(&view, cx);
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        view.update_in(cx, |app, window, cx| {
            app.open_new_worktree(&repo.id, window, cx);
            let Some(DialogState { dialog: Dialog::New { from, .. }, .. }) = &mut app.dialog else {
                panic!("the New Worktree dialog is open");
            };
            let place = from.place.as_mut().unwrap();
            place.measured = Some(none_on_file(measured(load(40.0, 4), load(0.1, 4))));
            assert_eq!(place.place, Place::Auto);
        });
        cx.simulate_input("stays");
        submit_as_a_host_is_lost(&view, "box", cx);
        eventually(cx, "the worktree is made on this Mac", |cx| {
            view.read_with(cx, |app, _| {
                if let Some(DialogState { error: Some(error), .. }) = &app.dialog {
                    panic!("the dialog failed: {error}");
                }
                app.dialog.is_none()
                    && app.selected.as_deref().is_some_and(|path| path.ends_with("/stays"))
            })
        });
        let made = view.read_with(cx, |app, _| app.selected.clone().unwrap());
        assert!(!hosts::is_host_path(&made));
        let expected = [(None, Some(made.clone()))];
        assert_eq!(reservations(&view, cx), expected, "none is left for the host");
        // The tests' worktrees are made outside the scratch folder.
        std::fs::remove_dir_all(&made).unwrap();
    }

    /// The same goes for a host that Automatic chose when herdr-core has not
    /// answered for too long by the time that is decided.
    #[gpui_kit::test]
    fn automatic_decides_again_when_herdr_core_stops_answering_meanwhile(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::super::test_support::app_on_repo_in_root;

        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        two_hosts(&view, cx);
        open_measured(&view, measured(load(40.0, 4), load(0.1, 4)), cx);
        assert_eq!(automatic(&view, cx).0.as_deref(), Some("box"));
        cx.simulate_input("stays");
        view.update_in(cx, |app, window, cx| {
            app.submit_dialog(window, cx);
            // What decides runs in the background, which the test has yet to run.
            assert!(app.dialog.as_ref().is_some_and(|state| state.busy));
            app.core.update(cx, |core, _| core.machines_recent = None);
        });
        is_made_here(&view, cx);
    }

    /// Two hosts that take turns being connected do not keep it from being
    /// decided: one that was lost is not chosen again for the same submission.
    #[gpui_kit::test]
    fn automatic_does_not_go_back_to_a_host_it_lost(cx: &mut gpui_kit::TestAppContext) {
        use super::super::test_support::{app_on_repo_in_root, eventually};

        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        two_hosts(&view, cx);
        set_connected(&view, &[("box", true), ("vps", true)], cx);
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        view.update_in(cx, |app, window, cx| {
            app.open_new_worktree(&repo.id, window, cx);
            let Some(DialogState { dialog: Dialog::New { from, .. }, .. }) = &mut app.dialog else {
                panic!("the New Worktree dialog is open");
            };
            // `box` has more room than `vps`.
            let mut both = measured(load(40.0, 4), load(0.1, 4));
            let vps = Candidate {
                machine: "vps".into(),
                load: Some(load(2.0, 4)),
                ..both.hosts[0].clone()
            };
            both.hosts.push(vps);
            from.place.as_mut().unwrap().measured = Some(none_on_file(both));
        });
        cx.simulate_input("back");
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        for (chosen, other) in [("box", "vps"), ("vps", "box")] {
            // One task at a time: the choice is on file, and has yet to be
            // looked at.
            let reserved = [(Some(chosen.to_owned()), None)];
            while reservations(&view, cx) != reserved {
                assert!(cx.executor().tick(), "{chosen} is never chosen");
            }
            set_connected(&view, &[(chosen, false), (other, true)], cx);
        }
        eventually(cx, "the worktree is made on this Mac", |cx| {
            view.read_with(cx, |app, _| {
                if let Some(DialogState { error: Some(error), .. }) = &app.dialog {
                    panic!("the dialog failed: {error}");
                }
                app.dialog.is_none()
                    && app.selected.as_deref().is_some_and(|path| path.ends_with("/back"))
            })
        });
        let made = view.read_with(cx, |app, _| app.selected.clone().unwrap());
        assert_eq!(reservations(&view, cx), [(None, Some(made.clone()))]);
        std::fs::remove_dir_all(&made).unwrap();
    }

    /// Closing the dialog while it is being decided where the worktree goes lets
    /// go of the room held for it, also when another dialog is open by then.
    #[gpui_kit::test]
    fn closing_the_dialog_while_it_is_decided_leaves_no_reservation(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::super::test_support::{app_on_repo_in_root, eventually};

        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        two_hosts(&view, cx);
        for opens_another in [false, true] {
            open_measured(&view, measured(load(40.0, 4), load(0.1, 4)), cx);
            cx.simulate_input("gone");
            view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
            // One task at a time: the choice is on file, and has yet to be
            // looked at.
            while reservations(&view, cx) != [(Some("box".to_owned()), None)] {
                assert!(cx.executor().tick(), "box is never chosen");
            }
            view.update_in(cx, |app, window, cx| {
                assert!(app.dialog.as_ref().is_some_and(|state| state.busy));
                app.close_dialog(window, cx);
                assert!(app.dialog.is_none());
            });
            if opens_another {
                open_measured(&view, measured(load(0.1, 4), load(0.1, 4)), cx);
            }
            eventually(cx, "its reservation is let go", |cx| reservations(&view, cx).is_empty());
            view.read_with(cx, |app, _| {
                assert_eq!(app.dialog.is_some(), opens_another);
                assert!(app.dialog.as_ref().is_none_or(|state| !state.busy));
            });
        }
    }

    /// So does closing it while the worktree is being made, if that fails.
    #[gpui_kit::test]
    fn a_failure_after_the_dialog_was_closed_leaves_no_reservation(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::super::test_support::{app_on_repo_in_root, core_that_is_up, eventually};

        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        two_hosts(&view, cx);
        // Here, where git refuses the name of the branch, and on a host that
        // cannot be asked anything, as herdr-core hangs up once it is chosen.
        for (mac, machine) in [(load(0.1, 4), None), (load(40.0, 4), Some("box".to_owned()))] {
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, _| {
                    core.host = None;
                    // Nothing is asked of a machine that did not say which it is.
                    core.machines.iter_mut().for_each(|known| known.id = known.name.clone());
                });
            });
            open_measured(&view, measured(mac, load(0.1, 4)), cx);
            cx.simulate_input("refused");
            let (up, open) = core_that_is_up();
            let asked = up.clone();
            view.update_in(cx, |app, window, cx| {
                let Some(DialogState { dialog: Dialog::New { branch, .. }, .. }) = &app.dialog
                else {
                    panic!("the New Worktree dialog is open");
                };
                let branch = branch.clone();
                // Only now, or the machines are measured again.
                app.core.update(cx, |core, _| core.host = Some(up));
                branch.update(cx, |input, cx| input.set_value("not..a..branch", window, cx));
                app.submit_dialog(window, cx);
            });
            let is_being_made = |app: &AppView| {
                let Some(DialogState { busy, dialog: Dialog::New { from, .. }, .. }) = &app.dialog
                else {
                    panic!("it failed before the dialog was closed");
                };
                *busy && from.place.as_ref().unwrap().decided.is_some()
            };
            while !view.read_with(cx, |app, _| is_being_made(app)) {
                assert!(cx.executor().tick(), "it is never decided");
            }
            assert_eq!(reservations(&view, cx), [(machine, None)]);
            drop(open);
            while asked.is_connected() {
                std::thread::sleep(Duration::from_millis(1));
            }
            view.update_in(cx, |app, window, cx| app.close_dialog(window, cx));
            eventually(cx, "its reservation is let go", |cx| reservations(&view, cx).is_empty());
        }
    }

    /// Another host with room takes the place of one that Automatic chose and that
    /// was lost meanwhile, but not of one the user chose by name.
    #[gpui_kit::test]
    fn a_host_lost_meanwhile_is_replaced_only_when_automatic_chose_it(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::super::test_support::{app_on_repo, eventually, linux_host};

        let (scratch, view, cx) = app_on_repo(cx);
        let Some((_host, home)) = linux_host("lm", &scratch, &view, cx) else {
            return;
        };
        let with_vps = |cx: &mut gpui_kit::VisualTestContext| {
            let vps = serde_json::json!({ "name": "vps", "target": "vps", "state": "connected" });
            let vps = serde_json::from_value(vps).unwrap();
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, _| {
                    core.machines.retain(|machine| machine.name != "vps");
                    core.machines.push(vps);
                    core.host_folders.set_takes_work("box", true);
                    core.host_folders.set_takes_work("vps", true);
                });
            });
        };
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        // Measured with `box` alone, which can be asked.
        new_worktree_place(&view, &repo, cx);
        with_vps(cx);
        view.update_in(cx, |app, _, cx| {
            let Some(DialogState { dialog: Dialog::New { from, .. }, .. }) = &mut app.dialog else {
                panic!("the New Worktree dialog is open");
            };
            // `vps` has more room than `box`.
            let mut both = measured(load(40.0, 4), load(2.0, 4));
            let vps = Candidate {
                machine: "vps".into(),
                load: Some(load(0.1, 4)),
                ..both.hosts[0].clone()
            };
            both.hosts.push(vps);
            from.place.as_mut().unwrap().measured = Some(none_on_file(both));
            app.set_new_worktree_place(Place::Host("vps".into()), cx);
        });
        cx.simulate_input("far");

        submit_as_a_host_is_lost(&view, "vps", cx);
        let error = |app: &AppView| app.dialog.as_ref().and_then(|state| state.error.clone());
        eventually(cx, "the host chosen by name is refused", |cx| {
            view.read_with(cx, |app, _| error(app).is_some())
        });
        view.read_with(cx, |app, _| {
            assert_eq!(error(app).unwrap().to_string(), "vps is out of reach");
        });
        eventually(cx, "its reservation is let go", |cx| reservations(&view, cx).is_empty());

        with_vps(cx);
        view.update(cx, |app, cx| app.set_new_worktree_place(Place::Auto, cx));
        submit_as_a_host_is_lost(&view, "vps", cx);
        let path = format!("ssh://box{home}/tempest/worktrees/repos-app/far");
        eventually(cx, "the worktree is made on the other host", |cx| {
            view.read_with(cx, |app, _| {
                if let Some(error) = error(app) {
                    panic!("the dialog failed: {error}");
                }
                app.selected.as_deref() == Some(path.as_str())
            })
        });
        assert_eq!(reservations(&view, cx), [(Some("box".to_owned()), Some(path))]);
    }

    #[gpui_kit::test]
    fn repository_settings_say_which_hosts_may_be_chosen(cx: &mut gpui_kit::TestAppContext) {
        use super::super::test_support::{app_on_repo_in_root, eventually};

        let (scratch, view, cx) = app_on_repo_in_root(cx);
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        let on_disk = || {
            let text = std::fs::read_to_string(scratch.config.join("repo-settings.json")).unwrap();
            let saved: serde_json::Value = serde_json::from_str(&text).unwrap();
            saved[&repo.path].get("automaticHosts").cloned()
        };
        let open = |cx: &mut gpui_kit::VisualTestContext| {
            view.update_in(cx, |app, window, cx| app.open_repo_settings(repo.clone(), window, cx));
            cx.run_until_parked();
        };
        let save = |cx: &mut gpui_kit::VisualTestContext| {
            view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
            eventually(cx, "the settings are saved", |cx| {
                view.read_with(cx, |app, _| app.dialog.is_none())
            });
        };
        let click = |selector: &'static str, cx: &mut gpui_kit::VisualTestContext| {
            let at = cx.debug_bounds(selector).unwrap_or_else(|| panic!("no {selector}"));
            cx.simulate_click(at.center(), gpui_kit::Modifiers::default());
            cx.run_until_parked();
        };

        // It can be kept on this Mac before there is any host.
        view.read_with(cx, |app, cx| assert!(app.core.read(cx).machines.is_empty()));
        open(cx);
        click("repo-automatic-hosts-Only selected hosts", cx);
        click("repo-automatic-hosts-This Mac only", cx);
        save(cx);
        assert_eq!(on_disk(), Some(serde_json::json!({ "mode": "thisMac" })));

        // A host that is out of reach can be selected, and one that was removed
        // is listed with it, to be cleared.
        two_hosts(&view, cx);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                let settings = RepoSettings {
                    automatic_hosts: Some(AutomaticHosts {
                        mode: AutomaticHostsMode::Selected,
                        hosts: ["box", "gone", "lost", "gone"].map(str::to_owned).to_vec(),
                    }),
                    ..Default::default()
                };
                let manager = core.manager.clone().unwrap();
                manager.lock().save_repo_settings(&repo.path, &settings).unwrap();
                core.repo_settings.insert(repo.path.clone(), settings.clone());
                let allowed = settings.automatic_hosts.unwrap();
                let row = |machine: &str, note| AutomaticHostRow { machine: machine.into(), note };
                let removed = Some("no longer one of your SSH hosts");
                let rows = |core: &super::super::AppCore, verified| {
                    let folders = &core.host_folders;
                    automatic_host_rows(&core.machines, verified, folders, &allowed)
                };
                assert_eq!(
                    rows(core, true),
                    [
                        row("box", None),
                        row("vps", Some("not connected")),
                        row("gone", removed),
                        row("lost", removed),
                    ]
                );
                let unsure = rows(core, false);
                assert_eq!(unsure[2], row("gone", Some("not connected")), "nobody knows yet");
                core.host_folders.set_takes_work("box", false);
                let note = rows(core, true)[0].note.unwrap();
                assert!(note.contains("does not take new worktrees"), "{note}");
            });
        });
        open(cx);
        click("repo-automatic-host-vps", cx);
        click("repo-automatic-host-gone", cx);
        assert!(cx.debug_bounds("repo-automatic-host-gone").is_none(), "cleared");
        save(cx);
        let kept = serde_json::json!({ "mode": "selected", "hosts": ["box", "lost", "vps"] });
        assert_eq!(on_disk(), Some(kept));

        open(cx);
        click("repo-automatic-hosts-This Mac only", cx);
        assert!(cx.debug_bounds("repo-automatic-host-box").is_none());
        save(cx);
        assert_eq!(on_disk(), Some(serde_json::json!({ "mode": "thisMac" })));
        view.read_with(cx, |app, cx| {
            assert!(!app.core.read(cx).automatic_hosts(&repo.path).allows("box"));
        });

        open(cx);
        click("repo-automatic-hosts-Any host", cx);
        save(cx);
        assert_eq!(on_disk(), None);

        // A Jujutsu repository is asked too, if a host could have it.
        for (is_colocated, asked) in [(true, true), (false, false)] {
            let repo = SourceRepo { vcs_type: VcsType::Jj, is_colocated, ..repo.clone() };
            view.update_in(cx, |app, window, cx| app.open_repo_settings(repo, window, cx));
            cx.run_until_parked();
            let shown = cx.debug_bounds("repo-automatic-hosts-Any host").is_some();
            assert_eq!(shown, asked, "colocated: {is_colocated}");
            view.update_in(cx, |app, window, cx| app.close_dialog(window, cx));
        }
    }

    /// A new worktree of a local repository is made on a host: by choice
    /// (cloning the repository there), then because this Mac is busy
    /// (in the clone that is now there); the host's worktrees are listed
    /// with the local repository's, follow what git does there, and are
    /// deleted there.
    #[gpui_kit::test]
    fn worktrees_of_a_local_repository_are_made_listed_and_deleted_on_a_host(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::super::test_support::{add_second_worktree, app_on_repo, eventually, git};
        use crate::host_fs::test_support::ScratchHost;
        use tempest_term::hosted::SessionHost;

        let Some(host) = ScratchHost::start_with_isolated_home("wt") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let far_home =
            host.far_home.as_ref().unwrap().path().canonicalize().unwrap().display().to_string();

        let (scratch, view, cx) = app_on_repo(cx);
        // The remote both machines know the repository by: a bare copy,
        // which the host's git reaches under the remote's address.
        let bare = scratch.repo.parent().unwrap().join("remote.git");
        git(&scratch.repo, &["clone", "-q", "--bare", ".", &bare.display().to_string()]);
        git(&scratch.repo, &["remote", "add", "origin", "git@example.test:team/app.git"]);
        std::fs::write(
            std::path::Path::new(&far_home).join(".gitconfig"),
            format!("[url \"{}\"]\n\tinsteadOf = git@example.test:team/app.git\n", bare.display()),
        )
        .unwrap();

        let machines = host.client.machines().unwrap();
        let repo = view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, cx| {
                core.host = Some(SessionHost::from_client(host.client.clone()));
                core.machines = machines;
                core.machines_answered(cx);
                core.repos[0].clone()
            })
        });

        // 1. The dialog offers the host, and stays here unless told.
        view.update_in(cx, |app, window, cx| app.open_new_worktree(&repo.id, window, cx));
        eventually(cx, "this Mac and the host are measured", |cx| {
            view.read_with(cx, |app, _| {
                let Some(DialogState { dialog: Dialog::New { from, .. }, .. }) = &app.dialog else {
                    return false;
                };
                from.place.as_ref().and_then(|place| place.measured.as_ref()).is_some_and(
                    |measured| {
                        measured.counted.local.is_some()
                            && measured.counted.hosts.iter().all(|host| host.load.is_some())
                    },
                )
            })
        });
        view.read_with(cx, |app, cx| {
            let Some(DialogState { dialog: Dialog::New { from, .. }, .. }) = &app.dialog else {
                panic!("the New Worktree dialog is open");
            };
            let place = from.place.as_ref().unwrap();
            assert_eq!(place.place, Place::Auto);
            assert_eq!(place.hosts.len(), 1);
            // No host takes work: Automatic is here, whatever the load.
            assert!(matches!(app.chosen_placement(place, cx), Placement::Here { .. }));
            assert!(app.host_worktree_request(cx).is_none());
        });

        // 2. Chosen by hand: the repository is cloned there, the worktree
        //    made, and it is the one in front.
        view.update_in(cx, |app, _, cx| {
            app.set_new_worktree_place(Place::Host("box".into()), cx);
        });
        cx.simulate_input("far-one");
        cx.simulate_keystrokes("enter");
        let clone = format!("{far_home}/tempest/repos/app");
        let first = format!("ssh://box{far_home}/tempest/worktrees/repos-app/far-one");
        eventually(cx, "the worktree is made on the host", |cx| {
            view.read_with(cx, |app, _| {
                // What went wrong is said, rather than waited out.
                if let Some(DialogState { error: Some(error), .. }) = &app.dialog {
                    panic!("the dialog failed: {error}");
                }
                app.selected.as_deref() == Some(first.as_str())
            })
        });
        view.read_with(cx, |app, cx| {
            assert!(app.dialog.is_none());
            let kept = &app.core.read(cx).host_folders;
            let there = kept.repo_at("box", &clone).expect("the clone is kept");
            assert!(there.managed);
            assert_eq!(there.local_repo.as_deref(), Some(repo.path.as_str()));
            assert_eq!(there.origin, RemoteId::of("git@example.test:team/app.git"));
            assert!(app.is_linked_host_repo(there, cx));
            let names: Vec<(String, Option<String>)> = kept
                .worktrees_of(there)
                .iter()
                .map(|folder| (folder.name.clone(), folder.branch.clone()))
                .collect();
            assert_eq!(
                names,
                vec![
                    ("app".to_owned(), Some("main".to_owned())),
                    ("far-one".to_owned(), Some("far-one".to_owned()))
                ]
            );
            assert!(app.notice.as_deref().is_some_and(|said| said.contains("was cloned to")));
        });
        assert!(
            std::path::Path::new(&format!(
                "{far_home}/tempest/worktrees/repos-app/far-one/notes.txt"
            ))
            .exists()
        );

        // 3. Because this Mac is busy: a host that takes work and has room
        //    gets it, in the clone that is already there. Not while that has
        //    another remote than it had, though: it may be another project,
        //    and nobody said that it is still the right clone.
        let set_remote = |url: &str| {
            git(std::path::Path::new(&clone), &["remote", "set-url", "origin", url]);
        };
        set_remote("git@example.test:team/moved.git");
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| core.host_folders.set_takes_work("box", true));
            app.open_new_worktree(&repo.id, window, cx);
        });
        eventually(cx, "measured again", |cx| {
            view.read_with(cx, |app, _| {
                matches!(&app.dialog, Some(DialogState { dialog: Dialog::New { from, .. }, .. })
                    if from.place.as_ref().is_some_and(|place| place.measured.is_some()))
            })
        });
        view.update_in(cx, |app, _, _| {
            let Some(DialogState { dialog: Dialog::New { from, .. }, .. }) = &mut app.dialog else {
                panic!("the New Worktree dialog is open");
            };
            let place = from.place.as_mut().unwrap();
            place.measured = Some(none_on_file(measured(load(40.0, 4), load(0.1, 4))));
        });
        cx.simulate_input("far-two");
        cx.simulate_keystrokes("enter");
        eventually(cx, "the clone is refused", |cx| {
            view.read_with(cx, |app, _| {
                let error = app.dialog.as_ref().and_then(|state| state.error.as_ref());
                error.is_some_and(|error| error.contains("has another remote than it had"))
            })
        });
        let task = std::path::Path::new(&far_home).join("tempest/worktrees/repos-app/far-two");
        assert!(!task.exists());
        view.read_with(cx, |app, cx| {
            let [there] = &app.core.read(cx).host_folders.repos[..] else { panic!("one clone") };
            assert_eq!(there.origin, RemoteId::of("git@example.test:team/app.git"));
        });
        set_remote("git@example.test:team/app.git");
        cx.simulate_keystrokes("enter");
        let second = format!("ssh://box{far_home}/tempest/worktrees/repos-app/far-two");
        eventually(cx, "the busy Mac sends it to the host", |cx| {
            view.read_with(cx, |app, _| app.selected.as_deref() == Some(second.as_str()))
        });
        view.read_with(cx, |app, cx| {
            let [there] = &app.core.read(cx).host_folders.repos[..] else { panic!("one clone") };
            assert_eq!(there.origin, RemoteId::of("git@example.test:team/app.git"));
            let said = app.notice.clone_text().unwrap_or_default();
            assert!(said.contains("This Mac is busy (load 40.0 on 4 cores)"), "{said}");
            assert!(!said.contains("cloned"), "{said}");
        });

        // 4. What git does there outside Tempest is followed.
        git(
            std::path::Path::new(&clone),
            &["worktree", "add", "-q", "-b", "by-hand", &format!("{far_home}/by-hand")],
        );
        view.update_in(cx, |app, window, cx| app.sync_host_repos("box", false, window, cx));
        let by_hand = format!("ssh://box{far_home}/by-hand");
        eventually(cx, "a worktree made by hand is listed", |cx| {
            view.read_with(cx, |app, cx| app.core.read(cx).host_folders.find(&by_hand).is_some())
        });
        git(std::path::Path::new(&clone), &["worktree", "remove", &format!("{far_home}/by-hand")]);
        view.update_in(cx, |app, window, cx| app.sync_host_repos("box", false, window, cx));
        eventually(cx, "and leaves when it is removed", |cx| {
            view.read_with(cx, |app, cx| app.core.read(cx).host_folders.find(&by_hand).is_none())
        });

        // 5. Deleting a worktree removes it there, with its branch.
        view.update_in(cx, |app, window, cx| app.remove_host_folder(&second, window, cx));
        eventually(cx, "the question is asked", |cx| cx.has_pending_prompt());
        cx.simulate_prompt_answer("Delete with Branch far-two");
        eventually(cx, "the worktree is gone from the host", |cx| {
            !std::path::Path::new(&format!("{far_home}/tempest/worktrees/repos-app/far-two"))
                .exists()
                && view
                    .read_with(cx, |app, cx| app.core.read(cx).host_folders.find(&second).is_none())
        });
        let branches = std::process::Command::new("git")
            .args(["branch", "--list", "far-two"])
            .current_dir(&clone)
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&branches.stdout).trim().is_empty());

        //    One that is gone together with its repository leaves the sidebar,
        //    one that is still there does not.
        git(
            std::path::Path::new(&clone),
            &["worktree", "add", "-q", "-b", "lost", &format!("{far_home}/lost")],
        );
        view.update_in(cx, |app, window, cx| app.sync_host_repos("box", false, window, cx));
        let lost = format!("ssh://box{far_home}/lost");
        let is_kept =
            |app: &AppView, cx: &App| app.core.read(cx).host_folders.find(&lost).is_some();
        eventually(cx, "the worktree is listed", |cx| view.read_with(cx, is_kept));
        let away = format!("{clone}-away");
        std::fs::rename(&clone, &away).unwrap();
        let issue = serde_json::json!({ "source": "github", "number": 1, "title": "", "url": "" });
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.issue_links.insert(lost.clone(), serde_json::from_value(issue).unwrap())
            })
        });
        for is_there in [true, false] {
            if !is_there {
                std::fs::remove_dir_all(format!("{far_home}/lost")).unwrap();
            }
            view.update_in(cx, |app, window, cx| {
                app.notice.set(String::new());
                app.remove_host_folder(&lost, window, cx);
            });
            eventually(cx, "the question is asked", |cx| cx.has_pending_prompt());
            cx.simulate_prompt_answer("Delete Worktree");
            eventually(cx, "it says that it was not deleted", |cx| {
                view.read_with(cx, |app, _| {
                    let said = app.notice.clone_text().unwrap_or_default();
                    said.contains("could not be deleted")
                })
            });
            assert_eq!(view.read_with(cx, is_kept), is_there);
            // What is made at its path later is not for its issue.
            let has_issue =
                view.read_with(cx, |app, cx| app.core.read(cx).issue_links.contains_key(&lost));
            assert_eq!(has_issue, is_there);
        }
        std::fs::rename(&away, &clone).unwrap();

        //    Keep asks the clone that a run's worktrees were made from, also about
        //    those that are not in the sidebar, and only keeps one that is there.
        let add = |name: &str| {
            let at = format!("{far_home}/{name}");
            git(std::path::Path::new(&clone), &["worktree", "add", "-q", "-b", name, &at]);
            at
        };
        add("run-a");
        // A tag called as its branch is makes no difference.
        git(std::path::Path::new(&clone), &["tag", "run-a"]);
        let locked = add("run-b");
        git(std::path::Path::new(&clone), &["worktree", "lock", &locked]);
        std::fs::remove_dir_all(&locked).unwrap();
        let here = add_second_worktree(&scratch, "run-c", &view, cx);
        let contestant = |name: &str| {
            let path = match name {
                "run-c" => here.clone(),
                _ => format!("ssh://box{far_home}/{name}"),
            };
            serde_json::json!({
                "id": name, "agent": "claude", "worktreeId": path, "worktreeName": name,
                "worktreePath": path, "branchName": name, "hostRepo": clone,
            })
        };
        let run = serde_json::json!({
            "id": "run", "name": "run", "repoId": "app", "repoPath": "/app", "repoName": "app",
            "prompt": "", "baseLabel": "main", "baseCommit": "c0", "createdAtMs": 1,
            "contestants": [contestant("run-a"), contestant("run-b"), contestant("run-c")],
        });
        view.update(cx, |app, cx| app.core.update(cx, |core, _| core.record_run(run)));
        let kept = |app: &AppView, cx: &App| app.core.read(cx).kept_of_run("run");
        let refused = [("run-b", false); 3];
        for (name, is_kept) in refused.into_iter().chain([("run-a", true)]) {
            let path = format!("ssh://box{far_home}/{name}");
            view.update_in(cx, |app, window, cx| {
                assert!(app.core.read(cx).host_folders.find(&path).is_none());
                app.notice.set(String::new());
                app.keep_contestant("run".into(), path.clone(), window, cx);
            });
            eventually(cx, "Keep has an answer", |cx| {
                let said = view.read_with(cx, |app, _| app.notice.clone_text());
                view.read_with(cx, kept).is_some()
                    || said.is_some_and(|said| {
                        said.contains("is missing") || said.contains("Cannot keep")
                    })
            });
            assert_eq!(view.read_with(cx, kept), is_kept.then_some(path));
            // Nor when only an empty folder is there, or one with a `.git` of no use.
            match std::path::Path::new(&locked).exists() {
                false => std::fs::create_dir_all(&locked).unwrap(),
                true => std::fs::write(format!("{locked}/.git"), "").unwrap(),
            }
        }
        let (run_a, away) = (format!("{far_home}/run-a"), format!("{far_home}/run-a-away"));
        // Those on hosts are asked about first, then those on this Mac.
        eventually(cx, "the locked one is asked about", |cx| cx.has_pending_prompt());
        // None is deleted while the one that is kept is missing.
        std::fs::rename(&run_a, &away).unwrap();
        view.update(cx, |app, _| app.notice.set(String::new()));
        cx.simulate_prompt_answer("Delete with Branches");
        eventually(cx, "it is refused", |cx| {
            let said = view.read_with(cx, |app, _| app.notice.clone_text());
            said.is_some_and(|said| said.contains("run-a is missing"))
        });
        std::fs::rename(&away, &run_a).unwrap();
        view.update_in(cx, |app, window, cx| {
            app.keep_contestant("run".into(), format!("ssh://box{run_a}"), window, cx)
        });
        eventually(cx, "the locked one is asked about again", |cx| cx.has_pending_prompt());
        cx.simulate_prompt_answer("Keep Them");
        eventually(cx, "the one on this Mac is asked about", |cx| {
            view.read_with(cx, |app, _| app.dialog.is_some())
        });
        // Not while the one that is kept is missing on its host.
        std::fs::rename(&run_a, &away).unwrap();
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "it is refused", |cx| {
            view.read_with(cx, |app, _| {
                let error = app.dialog.as_ref().and_then(|state| state.error.as_ref());
                error.is_some_and(|error| error.contains("run-a is missing"))
            })
        });
        assert!(std::path::Path::new(&here).exists());
        std::fs::rename(&away, &run_a).unwrap();
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "it is deleted", |cx| {
            let error = view
                .read_with(cx, |app, _| app.dialog.as_ref().and_then(|state| state.error.clone()));
            assert_eq!(error, None);
            !std::path::Path::new(&here).exists()
                && view.read_with(cx, |app, _| app.dialog.is_none())
        });
        std::fs::remove_dir_all(&locked).unwrap();
        git(std::path::Path::new(&clone), &["worktree", "unlock", &locked]);
        git(std::path::Path::new(&clone), &["worktree", "prune"]);
        git(std::path::Path::new(&clone), &["worktree", "remove", "--force", &run_a]);

        // 6. The main checkout's button takes the repository out of the
        //    sidebar and leaves the host as it is.
        let main = format!("ssh://box{clone}");
        view.update_in(cx, |app, window, cx| app.remove_host_folder(&main, window, cx));
        eventually(cx, "the question is asked", |cx| cx.has_pending_prompt());
        cx.simulate_prompt_answer("Remove");
        eventually(cx, "the repository leaves the sidebar", |cx| {
            view.read_with(cx, |app, cx| app.core.read(cx).host_folders.repos.is_empty())
        });
        view.read_with(cx, |app, cx| assert!(app.core.read(cx).host_folders.folders.is_empty()));
        assert!(std::path::Path::new(&clone).join("notes.txt").exists());
        assert!(
            std::path::Path::new(&format!("{far_home}/tempest/worktrees/repos-app/far-one"))
                .exists()
        );

        // 7. A folder added on the host that is a repository is kept as
        //    one, and linked to the repository here by its remote.
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders
                    .add("box", &format!("{far_home}/tempest/worktrees/repos-app/far-one"));
            });
            app.sync_host_repos("box", true, window, cx);
        });
        eventually(cx, "the folder is found to be a worktree of the clone", |cx| {
            view.read_with(cx, |app, cx| {
                let kept = &app.core.read(cx).host_folders;
                kept.repo_at("box", &clone).is_some_and(|there| {
                    there.local_repo.as_deref() == Some(repo.path.as_str())
                        && !there.managed
                        && kept.worktrees_of(there).len() == 2
                })
            })
        });

        // 8. One on record as made by Tempest stays that when the folder that
        //    leads to it is a worktree with a remote of its own.
        let far_one = format!("{far_home}/tempest/worktrees/repos-app/far-one");
        let git = |dir: &str, args: &[&str]| {
            let ran = std::process::Command::new("git").args(args).current_dir(dir).status();
            assert!(ran.unwrap().success(), "{args:?}");
        };
        git(&clone, &["config", "extensions.worktreeConfig", "true"]);
        git(&clone, &["config", "--unset", "remote.origin.url"]);
        for (dir, url) in
            [(&clone, "git@example.test:team/app.git"), (&far_one, "git@example.test:me/fork.git")]
        {
            git(dir, &["config", "--worktree", "remote.origin.url", url]);
        }
        let find_again = |app: &mut AppView, window: &mut Window, cx: &mut Context<AppView>| {
            app.core.update(cx, |core, _| {
                core.host_folders.repos[0].managed = true;
                core.host_folders.folders.clear();
                core.host_folders.add("box", &far_one);
            });
            app.sync_host_repos("box", true, window, cx);
        };
        view.update_in(cx, find_again);
        eventually(cx, "the folder is found to be its worktree again", |cx| {
            view.read_with(cx, |app, cx| {
                let kept = &app.core.read(cx).host_folders;
                kept.worktrees_of(kept.repo_at("box", &clone).unwrap()).len() == 2
            })
        });
        view.read_with(cx, |app, cx| {
            let there = app.core.read(cx).host_folders.repo_at("box", &clone).unwrap();
            assert!(there.managed);
            assert_eq!(there.origin, RemoteId::of("git@example.test:team/app.git"));
        });

        // 9. It is not that any more once it is found there without its remote.
        git(&clone, &["config", "--worktree", "--unset", "remote.origin.url"]);
        view.update_in(cx, find_again);
        eventually(cx, "the clone is not taken for Tempest's", |cx| {
            view.read_with(cx, |app, cx| {
                let there = app.core.read(cx).host_folders.repo_at("box", &clone);
                there.is_some_and(|there| !there.managed && there.origin.is_some())
            })
        });
    }

    /// Open New Worktree and wait until the machines are measured. Returns
    /// where it could go.
    fn new_worktree_place(
        view: &gpui_kit::Entity<AppView>,
        repo: &SourceRepo,
        cx: &mut gpui_kit::VisualTestContext,
    ) -> PlaceState {
        let place = |app: &AppView| match &app.dialog {
            Some(DialogState { dialog: Dialog::New { from, .. }, .. }) => from.place.clone(),
            _ => None,
        };
        view.update_in(cx, |app, window, cx| app.open_new_worktree(&repo.id, window, cx));
        super::super::test_support::eventually(cx, "the machines are measured", |cx| {
            view.read_with(cx, |app, _| place(app).is_some_and(|place| place.measured.is_some()))
        });
        view.read_with(cx, |app, _| place(app).unwrap())
    }

    /// A Jujutsu repository with a `.git` folder is a Git one on a host: its
    /// worktree there starts from the bookmark chosen, is listed under the
    /// repository and opens the Git view.
    #[gpui_kit::test]
    fn a_colocated_jujutsu_repository_has_git_worktrees_on_a_host(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::super::test_support::{app_on_jj_repo, eventually, git, linux_host};

        let Some((scratch, view, cx)) = app_on_jj_repo(cx, true) else {
            return;
        };
        let Some((_host, home)) = linux_host("jj", &scratch, &view, cx) else {
            return;
        };
        for name in ["main", "theirs"] {
            git(&scratch.repo, &["update-ref", &format!("refs/remotes/origin/{name}"), "HEAD"]);
        }
        let bare = scratch.repo.parent().unwrap().join("remote.git");
        // A commit of its own, on the remote alone.
        let other = scratch.repo.parent().unwrap().join("other");
        git(&bare, &["worktree", "add", "-q", "-b", "theirs", other.to_str().unwrap(), "main"]);
        std::fs::write(other.join("theirs.txt"), "theirs\n").unwrap();
        git(&other, &["add", "theirs.txt"]);
        git(
            &other,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@e.test",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qm",
                "theirs",
            ],
        );
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        assert_eq!(repo.vcs_type, VcsType::Jj);
        let place = new_worktree_place(&view, &repo, cx);
        assert_eq!((place.hosts, place.no_remote), (vec!["box".to_owned()], false));
        // `app_on_jj_repo` isolates `JJ_CONFIG`, so a remote-only bookmark is
        // still listed as `theirs@origin` even if the user's own `jj` config
        // auto-tracks remote bookmarks.
        eventually(cx, "the bookmarks are listed", |cx| {
            view.read_with(cx, |app, _| {
                matches!(&app.dialog, Some(DialogState { dialog: Dialog::New { branches, .. }, .. })
                    if branches.iter().any(|option| option.name == "theirs@origin" && !option.local))
            })
        });

        view.update_in(cx, |app, window, cx| {
            app.set_new_worktree_place(Place::Host("box".into()), cx);
            let Some(DialogState { dialog: Dialog::New { branch, .. }, .. }) = &app.dialog else {
                panic!("the New Worktree dialog is open");
            };
            branch.clone().update(cx, |input, cx| input.set_value("mine", window, cx));
        });
        // Refused before the repository is cloned there for nothing.
        cx.simulate_input("far");
        cx.simulate_keystrokes("enter");
        eventually(cx, "one that was not pushed is refused", |cx| {
            view.read_with(cx, |app, _| {
                app.dialog.as_ref().and_then(|state| state.error.as_ref()).is_some_and(|error| {
                    error.to_string().contains("knows of no mine on the remote")
                })
            })
        });
        assert!(!std::path::Path::new(&home).join("tempest/repos").exists());

        view.update_in(cx, |app, window, cx| {
            let Some(DialogState { dialog: Dialog::New { branch, .. }, .. }) = &app.dialog else {
                panic!("the New Worktree dialog is open");
            };
            branch.clone().update(cx, |input, cx| input.set_value("theirs", window, cx));
        });
        // The list has it as `theirs@origin`: the name alone is it too.
        view.update(cx, |app, _| {
            if let Some(DialogState { dialog: Dialog::New { branches, .. }, .. }) = &mut app.dialog
            {
                branches.clear();
            }
        });
        cx.simulate_keystrokes("enter");
        let folder = format!("{home}/tempest/worktrees/repos-app/far");
        let path = format!("ssh://box{folder}");
        eventually(cx, "the worktree is made on the host", |cx| {
            view.read_with(cx, |app, _| {
                if let Some(DialogState { error: Some(error), .. }) = &app.dialog {
                    panic!("the dialog failed: {error}");
                }
                app.selected.as_deref() == Some(path.as_str())
            })
        });
        let there = std::path::Path::new(&folder);
        assert!(there.join(".git").is_file() && !there.join(".jj").exists());
        assert!(there.join("theirs.txt").exists(), "it starts from theirs");
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let clone = core.host_folders.repos_linked_to(&repo.path).next().expect("its clone");
            assert!(app.is_linked_host_repo(clone, cx));
            let far = core.host_folders.find(&path).expect("it is listed");
            assert_eq!(far.repo.as_deref(), Some(clone.path.as_str()));
            assert_eq!(far.branch.as_deref(), Some("far"), "it has a branch of its own");
            assert_eq!(app.worktree_vcs(&path, cx), VcsType::Git);
            assert_eq!(app.worktree_vcs(&repo.path, cx), VcsType::Jj);
        });

        // One that is of another project by now is not linked, whatever is on
        // record of it.
        let clone =
            view.read_with(cx, |app, cx| app.core.read(cx).host_folders.repos[0].path.clone());
        let clone = std::path::PathBuf::from(clone);
        let ours = std::process::Command::new("git")
            .args(["config", "remote.origin.url"])
            .current_dir(&clone)
            .output()
            .unwrap();
        let ours = String::from_utf8(ours.stdout).unwrap().trim().to_owned();
        git(&clone, &["remote", "set-url", "origin", "git@example.test:team/other.git"]);
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| core.host_folders.repos[0].local_repo = None);
            app.sync_host_repos("box", true, window, cx);
        });
        for _ in 0..20 {
            cx.run_until_parked();
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        view.read_with(cx, |app, cx| {
            assert_eq!(app.core.read(cx).host_folders.repos_linked_to(&repo.path).count(), 0);
        });
        git(&clone, &["remote", "set-url", "origin", &ours]);

        // A clone kept without a link, as from before, is linked by its remote.
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| core.host_folders.repos[0].local_repo = None);
            app.sync_host_repos("box", true, window, cx);
        });
        eventually(cx, "the clone is linked again", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).host_folders.repos_linked_to(&repo.path).count() == 1
            })
        });

        // This Mac is busy, but no host can start from what was not pushed.
        git(&scratch.repo, &["branch", "mine", "main"]);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| core.host_folders.set_takes_work("box", true));
        });
        for (bookmark, goes) in [("mine", false), ("main", true)] {
            new_worktree_place(&view, &repo, cx);
            eventually(cx, "the bookmarks are listed again", |cx| {
                view.read_with(cx, |app, _| {
                    matches!(&app.dialog, Some(DialogState { dialog: Dialog::New { branches, .. }, .. })
                        if branches.iter().any(|option| option.name == bookmark))
                })
            });
            view.update_in(cx, |app, window, cx| {
                let Some(DialogState { dialog: Dialog::New { branch, from, .. }, .. }) =
                    &mut app.dialog
                else {
                    panic!("the New Worktree dialog is open");
                };
                from.place.as_mut().unwrap().measured =
                    Some(none_on_file(measured(load(40.0, 4), load(0.1, 4))));
                branch.clone().update(cx, |input, cx| input.set_value(bookmark, window, cx));
            });
            let name = format!("from-{bookmark}-{}", std::process::id());
            cx.simulate_input(&name);
            cx.simulate_keystrokes("enter");
            eventually(cx, "the worktree is made", |cx| {
                view.read_with(cx, |app, _| {
                    if let Some(DialogState { error: Some(error), .. }) = &app.dialog {
                        panic!("the dialog failed: {error}");
                    }
                    app.selected.as_deref().is_some_and(|path| path.ends_with(&name))
                })
            });
            let made = view.read_with(cx, |app, _| app.selected.clone().unwrap());
            assert_eq!(hosts::is_host_path(&made), goes, "{bookmark}: {made}");
            if !goes {
                assert!(std::path::Path::new(&made).join(".jj").exists());
                // The tests' worktrees are made outside the scratch folder.
                std::fs::remove_dir_all(&made).unwrap();
            }
        }
    }

    /// With `remotes.origin.auto-track-bookmarks = "*"`, `jj` tracks remote
    /// bookmarks locally and New Worktree lists them without `@origin`.
    /// Starting a host worktree from one still works for both an explicit host
    /// and Automatic placement, and stays on this Mac once it has unpushed
    /// commits.
    #[gpui_kit::test]
    fn a_colocated_jujutsu_repository_with_auto_tracked_bookmarks_starts_on_a_host(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::super::test_support::{app_on_jj_repo_with_config, eventually, git, linux_host};

        let Some((scratch, view, cx)) = app_on_jj_repo_with_config(
            cx,
            true,
            "[remotes.origin]\nauto-track-bookmarks = \"*\"\n",
        ) else {
            return;
        };
        let Some((_host, home)) = linux_host("ja", &scratch, &view, cx) else {
            return;
        };
        for name in ["main", "theirs"] {
            git(&scratch.repo, &["update-ref", &format!("refs/remotes/origin/{name}"), "HEAD"]);
        }
        let bare = scratch.repo.parent().unwrap().join("remote.git");
        let other = scratch.repo.parent().unwrap().join("other");
        git(&bare, &["worktree", "add", "-q", "-b", "theirs", other.to_str().unwrap(), "main"]);
        std::fs::write(other.join("theirs.txt"), "theirs\n").unwrap();
        git(&other, &["add", "theirs.txt"]);
        git(
            &other,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@e.test",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qm",
                "theirs",
            ],
        );
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        assert_eq!(repo.vcs_type, VcsType::Jj);

        // `jj` auto-tracks `theirs@origin`, so New Worktree lists it bare.
        let place = new_worktree_place(&view, &repo, cx);
        assert_eq!((place.hosts, place.no_remote), (vec!["box".to_owned()], false));
        eventually(cx, "the auto-tracked bookmark is listed without @origin", |cx| {
            view.read_with(cx, |app, _| {
                matches!(&app.dialog, Some(DialogState { dialog: Dialog::New { branches, .. }, .. })
                    if branches.iter().any(|option| option.name == "theirs" && option.local)
                        && !branches.iter().any(|option| option.name == "theirs@origin"))
            })
        });

        // Explicit host starts from `origin/theirs` when given the bare name.
        view.update_in(cx, |app, window, cx| {
            app.set_new_worktree_place(Place::Host("box".into()), cx);
            let Some(DialogState { dialog: Dialog::New { branch, .. }, .. }) = &app.dialog else {
                panic!("the New Worktree dialog is open");
            };
            branch.clone().update(cx, |input, cx| input.set_value("theirs", window, cx));
        });
        cx.simulate_input("far");
        cx.simulate_keystrokes("enter");
        let folder = format!("{home}/tempest/worktrees/repos-app/far");
        let path = format!("ssh://box{folder}");
        eventually(cx, "the explicit host worktree is made", |cx| {
            view.read_with(cx, |app, _| {
                if let Some(DialogState { error: Some(error), .. }) = &app.dialog {
                    panic!("the dialog failed: {error}");
                }
                app.selected.as_deref() == Some(path.as_str())
            })
        });
        let there = std::path::Path::new(&folder);
        assert!(there.join(".git").is_file() && !there.join(".jj").exists());
        assert!(there.join("theirs.txt").exists(), "it starts from theirs");

        // Automatic placement on a busy Mac also sends an unmodified
        // auto-tracked bookmark to the host, and keeps it here once it has
        // unpushed local commits.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| core.host_folders.set_takes_work("box", true));
        });
        for (label, advance_local, goes) in
            [("auto-pushed", false, true), ("auto-ahead", true, false)]
        {
            if advance_local {
                scratch.jj(&["--quiet", "new", "theirs", "-m", "local"]);
                scratch.jj(&["--quiet", "bookmark", "set", "theirs", "-r", "@"]);
            }
            new_worktree_place(&view, &repo, cx);
            eventually(cx, "the auto-tracked bookmark is listed again", |cx| {
                view.read_with(cx, |app, _| {
                    matches!(&app.dialog, Some(DialogState { dialog: Dialog::New { branches, .. }, .. })
                        if branches.iter().any(|option| option.name == "theirs" && option.local))
                })
            });
            view.update_in(cx, |app, window, cx| {
                let Some(DialogState { dialog: Dialog::New { branch, from, .. }, .. }) =
                    &mut app.dialog
                else {
                    panic!("the New Worktree dialog is open");
                };
                from.place.as_mut().unwrap().measured =
                    Some(none_on_file(measured(load(40.0, 4), load(0.1, 4))));
                branch.clone().update(cx, |input, cx| input.set_value("theirs", window, cx));
            });
            let name = format!("{label}-{}", std::process::id());
            cx.simulate_input(&name);
            cx.simulate_keystrokes("enter");
            eventually(cx, "the automatic worktree is made", |cx| {
                view.read_with(cx, |app, _| {
                    if let Some(DialogState { error: Some(error), .. }) = &app.dialog {
                        panic!("the dialog failed: {error}");
                    }
                    app.selected.as_deref().is_some_and(|path| path.ends_with(&name))
                })
            });
            let made = view.read_with(cx, |app, _| app.selected.clone().unwrap());
            assert_eq!(hosts::is_host_path(&made), goes, "{label}: {made}");
            if goes {
                let dir = made.strip_prefix("ssh://box").unwrap();
                assert!(std::path::Path::new(dir).join("theirs.txt").exists());
            } else {
                assert!(std::path::Path::new(&made).join(".jj").exists());
                std::fs::remove_dir_all(&made).unwrap();
            }
        }
    }

    /// A repository that no host could get stays on this Mac.
    #[gpui_kit::test]
    fn a_jujutsu_repository_no_host_can_clone_stays_here(cx: &mut gpui_kit::TestAppContext) {
        use super::super::test_support::{app_on_jj_repo, git, linux_host};

        let Some((scratch, view, cx)) = app_on_jj_repo(cx, true) else {
            return;
        };
        let Some(_host) = linux_host("jn", &scratch, &view, cx) else {
            return;
        };
        git(&scratch.repo, &["remote", "remove", "origin"]);
        let repo = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders.set_takes_work("box", true);
                core.repos[0].clone()
            })
        });
        let place = new_worktree_place(&view, &repo, cx);
        assert!(place.no_remote && place.hosts.is_empty());
        assert!(
            place.measured.unwrap().counted.hosts.is_empty(),
            "Automatic has no host to choose"
        );

        // Without a `.git` folder there is no choice at all.
        view.update_in(cx, |app, _, cx| {
            let without = SourceRepo { is_colocated: false, ..repo };
            assert_eq!(app.initial_place(&without, cx), None);
        });
    }

    /// A clone Tempest made that the user has deleted on its host is made again,
    /// but not while a worktree of it is still there.
    #[gpui_kit::test]
    fn a_clone_deleted_on_a_host_is_made_again_for_a_new_worktree(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::super::test_support::{app_on_repo, eventually, linux_host};

        let (scratch, view, cx) = app_on_repo(cx);
        let Some((_host, home)) = linux_host("da", &scratch, &view, cx) else {
            return;
        };
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        // One is on record from before, and was deleted.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders.add_repo(HostRepo {
                    machine: "box".into(),
                    path: format!("{home}/tempest/repos/older"),
                    name: "older".into(),
                    local_repo: Some(repo.path.clone()),
                    origin: None,
                    managed: true,
                });
            })
        });
        // The path of the worktree that was made, or what the dialog says.
        let older = format!("{home}/tempest/repos/older");
        let make_in = |repo_there: Option<&String>,
                       name: &str,
                       cx: &mut gpui_kit::VisualTestContext|
         -> Result<String, String> {
            let request = HostWorktreeRequest {
                machine: "box".into(),
                repo: repo_there.cloned(),
                local_repo: Some(repo.path.clone()),
                name: name.into(),
                branch: None,
                use_existing_branch: false,
                start_from: None,
                because: None,
                reservation: None,
            };
            view.update_in(cx, |app, window, cx| {
                app.open_new_worktree(&repo.id, window, cx);
                app.start_host_worktree(request, window, cx);
            });
            let path = format!("ssh://box{home}/tempest/worktrees/repos-app/{name}");
            let error = |app: &AppView| app.dialog.as_ref().and_then(|state| state.error.clone());
            eventually(cx, "it is made or refused", |cx| {
                view.read_with(cx, |app, _| {
                    app.selected.as_deref() == Some(&path) || error(app).is_some()
                })
            });
            view.read_with(cx, |app, _| error(app).map_or(Ok(path), |error| Err(error.to_string())))
        };
        let make = |name: &str, cx: &mut gpui_kit::VisualTestContext| make_in(None, name, cx);
        let clone = format!("{home}/tempest/repos/app");
        let is_there = |path: &str| std::path::Path::new(path).exists();

        let first = make("far-one", cx).unwrap();
        assert!(is_there(&clone));
        view.read_with(cx, |app, cx| {
            let folders = &app.core.read(cx).host_folders;
            let preferred = folders.repo_for("box", &repo.path, None).unwrap();
            assert_eq!((&preferred.path, preferred.managed), (&clone, true));
        });

        std::fs::remove_dir_all(&clone).unwrap();
        let folder = first.strip_prefix("ssh://box").unwrap();
        let why = make("far-two", cx).unwrap_err();
        assert!(why.contains(&format!("its worktree at {folder} is still there")), "{why}");
        assert!(!is_there(&clone) && is_there(folder));
        view.read_with(cx, |app, cx| {
            assert!(app.core.read(cx).host_folders.find(&first).is_some(), "it stays listed");
        });

        //    Nor when it is asked for in the other one, which has none.
        let why = make_in(Some(&older), "far-two", cx).unwrap_err();
        assert!(why.contains(&format!("its worktree at {folder} is still there")), "{why}");
        assert!(!is_there(&clone));
        //    Nor while only its launch is on record, as it is not listed yet.
        let paths = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders.folders.clear();
                core.paths.clone()
            })
        });
        let launch = serde_json::json!({ &first: {
            "tracker": "linear", "repoId": repo.id, "repoPath": repo.path,
            "worktreePath": first, "issueLabel": "TEM-1", "issueTitle": "Task",
            "agentKind": "claude", "prompt": "Go on with it",
        } });
        let launches = paths.root().join("linear-pending-launches.json");
        std::fs::write(&launches, launch.to_string()).unwrap();
        let why = make("far-two", cx).unwrap_err();
        assert!(why.contains(&format!("its worktree at {folder} is still there")), "{why}");
        assert!(!is_there(&clone));

        std::fs::remove_dir_all(folder).unwrap();
        make("far-two", cx).unwrap();
        assert!(is_there(&clone));
    }

    /// A host that has to clone a repository whose address looks like it has a
    /// token in it is given the address only once the user agrees, and
    /// `hosts.json` has nothing of it.
    #[gpui_kit::test]
    fn a_host_is_sent_what_may_be_a_token_only_once_the_user_agrees(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::super::test_support::{app_on_repo, eventually, git};
        use crate::host_fs::test_support::ScratchHost;
        use tempest_term::hosted::SessionHost;

        let Some(host) = ScratchHost::start_with_isolated_home("tk") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let far_home = host.far_home.as_ref().unwrap().path().canonicalize().unwrap();
        let (scratch, view, cx) = app_on_repo(cx);
        let bare = scratch.repo.parent().unwrap().join("remote.git");
        git(&scratch.repo, &["clone", "-q", "--bare", ".", &bare.display().to_string()]);
        let token = "a1b2c3d4e5f6a7b8c9d0";
        let address = format!("https://forge.test/{token}/team/app.git");
        git(&scratch.repo, &["remote", "add", "origin", &address]);
        let config = format!("[url \"{}\"]\n\tinsteadOf = {address}\n", bare.display());
        std::fs::write(far_home.join(".gitconfig"), config).unwrap();

        let machines = host.client.machines().unwrap();
        view.update_in(cx, |app, window, cx| {
            let repo = app.core.update(cx, |core, _| {
                core.host = Some(SessionHost::from_client(host.client.clone()));
                core.machines = machines;
                core.repos[0].clone()
            });
            app.open_new_worktree(&repo.id, window, cx);
            app.set_new_worktree_place(Place::Host("box".into()), cx);
        });
        cx.simulate_input("far");
        cx.simulate_keystrokes("enter");
        eventually(cx, "the question is asked", |cx| cx.has_pending_prompt());
        let (title, detail) = cx.pending_prompt().unwrap();
        assert_eq!(title, "Send this repository's address to box?");
        assert!(detail.contains("https://forge.test/…/team/app.git, looks like"), "{detail}");
        assert!(!detail.contains(token), "{detail}");
        cx.simulate_prompt_answer("Cancel");
        eventually(cx, "the dialog can be used again", |cx| {
            view.read_with(cx, |app, _| {
                let state = app.dialog.as_ref().expect("the dialog is still open");
                !state.busy && state.error.is_none()
            })
        });
        let clone = far_home.join("tempest/repos/app");
        assert!(!clone.exists());

        cx.simulate_keystrokes("enter");
        eventually(cx, "the question is asked again", |cx| cx.has_pending_prompt());
        cx.simulate_prompt_answer("Send and Clone");
        eventually(cx, "the worktree is made on the host", |cx| {
            view.read_with(cx, |app, _| {
                if let Some(DialogState { error: Some(error), .. }) = &app.dialog {
                    panic!("the dialog failed: {error}");
                }
                app.dialog.is_none()
            })
        });
        assert!(clone.join("notes.txt").exists());
        let paths = view.read_with(cx, |app, cx| app.core.read(cx).paths.clone());
        let file = paths.root().join("hosts.json");
        eventually(cx, "the clone is saved", |_| {
            std::fs::read_to_string(&file).is_ok_and(|saved| saved.contains("tempest/repos/app"))
        });
        let saved = std::fs::read_to_string(&file).unwrap();
        assert!(saved.contains("remoteId") && !saved.contains(token), "{saved}");
    }

    /// Once a host's name belongs to another machine, none of its saved folder
    /// or repository paths are sent to the new machine — before or after the
    /// app's machine list catches up — and the sidebar flags the mismatch until
    /// the old folders are removed.
    #[gpui_kit::test]
    fn saved_paths_are_never_sent_to_another_machine_of_the_same_name(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use super::super::test_support::{app_on_repo, eventually, git};
        use crate::host_fs::test_support::ScratchHost;
        use tempest_term::hosted::SessionHost;

        let Some(host) = ScratchHost::start_with_isolated_home("t158") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let home = host.far_home.as_ref().unwrap().path().canonicalize().unwrap();
        let (scratch, view, cx) = app_on_repo(cx);
        let at = |name: &str| home.join(name).display().to_string();
        let (repo_dir, wt_dir, plain_dir, fresh_dir) =
            (at("client-alpha"), at("client-alpha-wt"), at("client-beta"), at("new-box-dir"));
        git(&scratch.repo, &["clone", "-q", ".", &repo_dir]);
        git(std::path::Path::new(&repo_dir), &["worktree", "add", "-q", "-b", "feat", &wt_dir]);
        std::fs::create_dir(&plain_dir).unwrap();
        std::fs::create_dir(&fresh_dir).unwrap();

        let exec_calls = Arc::new(AtomicUsize::new(0));
        let counted = exec_calls.clone();
        let relay = host.local_core.spoiling_answers(move |method| {
            if method == "machine.exec" {
                counted.fetch_add(1, Ordering::SeqCst);
            }
            None
        });
        let relay_client = tempest_hc::HcClient::connect_socket(&relay).unwrap();
        let machines_a = relay_client.machines().unwrap();
        let machine_a = machines_a.iter().find(|m| m.name == "box").unwrap().clone();

        // Add repo and plain folder on machine A through Add a Folder so `box`
        // is bound to machine A's `(target, id)`.
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.host = Some(SessionHost::from_client(relay_client.clone()));
                core.machines = machines_a.clone();
            });
            app.open_add_host_folder("box", window, cx);
            app.submit_add_host_folder("box".into(), repo_dir.clone(), window, cx);
        });
        eventually(cx, "machine A repo and worktree are synced and bound", |cx| {
            view.read_with(cx, |app, cx| {
                let folders = &app.core.read(cx).host_folders;
                folders.repo_at("box", &repo_dir).is_some()
                    && folders.find(&hosts::host_path("box", &wt_dir).unwrap()).is_some()
                    && folders
                        .machine_identity("box")
                        .is_some_and(|id| id.matches(&machine_a.target, &machine_a.id))
            })
        });
        view.update_in(cx, |app, window, cx| {
            app.open_add_host_folder("box", window, cx);
            app.submit_add_host_folder("box".into(), plain_dir.clone(), window, cx);
        });
        eventually(cx, "plain folder is added on machine A", |cx| {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .host_folders
                    .find(&hosts::host_path("box", &plain_dir).unwrap())
                    .is_some()
            })
        });

        // Now reassign the name `box` in herdr-core to a completely different
        // machine (machine B), BEFORE the app's `core.machines` has refreshed.
        host.client.remove_machine("box").unwrap();
        let _far_b = host.add_machine("box");
        let machines_b = relay_client.machines().unwrap();
        let machine_b = machines_b.iter().find(|m| m.name == "box").unwrap().clone();
        assert_ne!(
            (&machine_a.target, &machine_a.id),
            (&machine_b.target, &machine_b.id),
            "replacement machine must have a distinct identity"
        );

        // 1. Stale `core.machines` (still has machine A): ZERO `machine.exec`
        // calls may reach machine B — including Add a Folder for a path that is
        // ALREADY in the sidebar and exists on machine B (the TEM-158 repro).
        exec_calls.store(0, Ordering::SeqCst);
        view.update_in(cx, |app, window, cx| {
            app.open_add_host_folder("box", window, cx);
            app.submit_add_host_folder("box".into(), repo_dir.clone(), window, cx);
        });
        eventually(cx, "Add a Folder refuses an already-kept path on another machine", |cx| {
            view.read_with(cx, |app, _| {
                app.dialog
                    .as_ref()
                    .and_then(|state| state.error.as_deref())
                    .is_some_and(|error| error.contains("another machine"))
            })
        });
        assert_eq!(exec_calls.load(Ordering::SeqCst), 0, "Add a Folder must not exec on machine B");

        // Also when `BoundHcRunner::new` fails upfront (empty machine id).
        view.update_in(cx, |app, window, cx| {
            app.close_dialog(window, cx);
            app.core.update(cx, |core, _| core.machines[0].id.clear());
            app.open_add_host_folder("box", window, cx);
            app.submit_add_host_folder("box".into(), repo_dir.clone(), window, cx);
        });
        eventually(cx, "Add a Folder refuses when machine id is empty", |cx| {
            view.read_with(cx, |app, _| {
                app.dialog
                    .as_ref()
                    .and_then(|state| state.error.as_deref())
                    .is_some_and(|error| error.contains("did not say which machine"))
            })
        });
        assert_eq!(exec_calls.load(Ordering::SeqCst), 0, "empty id must not exec on machine B");

        // Restore stale machine A in `core.machines` and invoke `sync_host_repos`,
        // `ask_for_worktrees_again`, `remove_host_worktree`, `refresh_sidebar_info`,
        // `pr_place`, and `scan_branches`: none may run `machine.exec` on B.
        let wt_host_path = hosts::host_path("box", &wt_dir).unwrap();
        view.update_in(cx, |app, window, cx| {
            app.close_dialog(window, cx);
            app.core.update(cx, |core, _| core.machines = machines_a.clone());
            app.sync_host_repos("box", true, window, cx);
            app.sync_host_repos("box", false, window, cx);
            app.ask_for_worktrees_again("box", &repo_dir, vec![wt_host_path.clone()], window, cx);
            app.remove_host_worktree(&wt_host_path, window, cx);
            app.core.update(cx, |core, cx| {
                core.refresh_sidebar_info(cx);
                core.discover_branch_prs(cx);
                let err = core.bound_host_runner("box").unwrap().verify().unwrap_err();
                assert!(err.contains("another machine"), "{err}");
            });
        });
        // Let all spawned background tasks finish and settle.
        cx.run_until_parked();
        eventually(cx, "ask_for_worktrees_again settled without exec", |cx| {
            view.read_with(cx, |app, cx| app.core.read(cx).host_worktrees_in_doubt.is_empty())
        });
        assert_eq!(
            exec_calls.load(Ordering::SeqCst),
            0,
            "stale machine list must never send saved paths to machine B"
        );

        // 2. Now `apply_machines_update` updates `core.machines` to machine B.
        // Machine A's saved identity must stay intact, no sync or retry may be
        // queued, the sidebar must show the mismatch warning, and every host
        // operation must refuse without sending any `machine.exec`.
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.pending_host_syncs.clear();
                core.pending_editor_retries.clear();
            });
            app.apply_machines_update(machines_b.clone(), None, cx);
            let core = app.core.read(cx);
            assert!(core.host_is_another_machine("box"));
            assert!(!core.pending_host_syncs.contains_key("box"));
            assert!(!core.pending_editor_retries.contains("box"));
            assert!(!app.connected_hosts(cx).contains(&"box".to_owned()));
            assert!(core.bound_host_runner("box").is_err());
            assert!(core.host_worktree_timestamp_batches().is_none());
            // Sidebar renders the mismatch warning row.
            let _ = window;
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("host-another-machine-box").is_some(),
            "sidebar should show the another-machine warning for box"
        );

        // Reset counter after helper probe (which probes `$HOME`, not saved
        // paths) and verify every saved-path operation sends 0 exec calls.
        eventually(cx, "helper probe settled", |cx| {
            view.read_with(cx, |app, cx| {
                !matches!(
                    app.core.read(cx).host_helpers.get("box"),
                    Some(super::super::hosts::HostHelperUiState::Checking)
                )
            })
        });
        exec_calls.store(0, Ordering::SeqCst);
        view.update_in(cx, |app, window, cx| {
            app.sync_host_repos("box", true, window, cx);
            app.sync_host_repos("box", false, window, cx);
            app.ask_for_worktrees_again("box", &repo_dir, vec![wt_host_path.clone()], window, cx);
            app.remove_host_worktree(&wt_host_path, window, cx);
            assert!(
                app.notice.clone_text().is_some_and(|text| text.contains("another machine")),
                "remove_host_worktree should tell the user box is another machine"
            );
            app.open_add_host_folder("box", window, cx);
            app.submit_add_host_folder("box".into(), repo_dir.clone(), window, cx);
            assert!(
                app.dialog
                    .as_ref()
                    .and_then(|state| state.error.as_deref())
                    .is_some_and(|error| error.contains("another machine"))
            );
            app.close_dialog(window, cx);
            app.core.update(cx, |core, cx| {
                core.refresh_sidebar_info(cx);
                core.discover_branch_prs(cx);
            });
        });
        cx.run_until_parked();
        assert_eq!(
            exec_calls.load(Ordering::SeqCst),
            0,
            "updated machine list must still send zero saved paths to machine B"
        );

        // 3. Removing the old repository and plain folder clears the old
        // identity, clears the sidebar warning, and lets machine B be used.
        let plain_host_path = hosts::host_path("box", &plain_dir).unwrap();
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, cx| {
                core.host_folders.remove_repo("box", &repo_dir);
                core.host_folders.remove(&plain_host_path);
                cx.notify();
            });
            assert!(!app.core.read(cx).host_is_another_machine("box"));
            assert!(app.core.read(cx).host_folders.machine_identity("box").is_none());
            app.open_add_host_folder("box", window, cx);
            app.submit_add_host_folder("box".into(), fresh_dir.clone(), window, cx);
        });
        eventually(cx, "folder on machine B is added and bound to machine B", |cx| {
            view.read_with(cx, |app, cx| {
                let folders = &app.core.read(cx).host_folders;
                folders.find(&hosts::host_path("box", &fresh_dir).unwrap()).is_some()
                    && folders
                        .machine_identity("box")
                        .is_some_and(|id| id.matches(&machine_b.target, &machine_b.id))
            })
        });
        assert!(
            cx.debug_bounds("host-another-machine-box").is_none(),
            "warning disappears once old folders are removed"
        );
    }

    #[gpui_kit::test]
    fn deleting_a_host_worktree_or_fan_out_loser_keeps_a_branch_with_a_new_commit(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::super::test_support::{app_on_repo, eventually, git};
        use crate::host_fs::test_support::ScratchHost;
        use tempest_core::vcs::BRANCH_MOVED_ERROR;
        use tempest_term::hosted::SessionHost;

        let Some(host) = ScratchHost::start_with_isolated_home("branch-move") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let far_home =
            host.far_home.as_ref().unwrap().path().canonicalize().unwrap().display().to_string();

        let (scratch, view, cx) = app_on_repo(cx);
        let clone = format!("{far_home}/app");
        git(&scratch.repo, &["clone", "-q", ".", &clone]);
        let wt_dir = format!("{far_home}/wt-late");
        git(std::path::Path::new(&clone), &["worktree", "add", "-q", "-b", "late", &wt_dir]);

        let machines = host.client.machines().unwrap();
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, cx| {
                core.host = Some(SessionHost::from_client(host.client.clone()));
                core.machines = machines;
                core.machines_answered(cx);
            });
        });
        view.update_in(cx, |app, window, cx| {
            app.open_add_host_folder("box", window, cx);
            app.submit_add_host_folder("box".into(), clone.clone(), window, cx);
        });
        let wt_ssh = format!("ssh://box{wt_dir}");
        eventually(cx, "host worktree is listed", |cx| {
            view.read_with(cx, |app, cx| app.core.read(cx).host_folders.find(&wt_ssh).is_some())
        });

        // 1. Delete with Branch: a new commit made while the prompt is open keeps the branch.
        view.update_in(cx, |app, window, cx| app.remove_host_folder(&wt_ssh, window, cx));
        eventually(cx, "delete prompt is shown", |cx| cx.has_pending_prompt());
        git(std::path::Path::new(&wt_dir), &["commit", "-q", "--allow-empty", "-m", "late commit"]);
        let late_oid = String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "refs/heads/late"])
                .current_dir(&clone)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        cx.simulate_prompt_answer("Delete with Branch late");
        eventually(cx, "worktree is deleted and branch-kept notice is shown", |cx| {
            !std::path::Path::new(&wt_dir).exists()
                && view.read_with(cx, |app, _| {
                    app.notice.clone_text().is_some_and(|said| said.contains(BRANCH_MOVED_ERROR))
                })
        });
        let after_oid = String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "refs/heads/late"])
                .current_dir(&clone)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        assert_eq!(after_oid, late_oid, "branch with late commit must be preserved");

        // 2. Fan-out Delete with Branches: keeps a loser's branch that got a new
        //    commit while the prompt was open, and deletes an unchanged loser's branch.
        let add = |name: &str| {
            let at = format!("{far_home}/{name}");
            git(std::path::Path::new(&clone), &["worktree", "add", "-q", "-b", name, &at]);
            at
        };
        let winner = add("win");
        let moved = add("loser-moved");
        let same = add("loser-same");
        let contestant = |name: &str| {
            let path = format!("ssh://box{far_home}/{name}");
            serde_json::json!({
                "id": name, "agent": "claude", "worktreeId": path, "worktreeName": name,
                "worktreePath": path, "branchName": name, "hostRepo": clone,
            })
        };
        let run = serde_json::json!({
            "id": "run-branch-move", "name": "run", "repoId": "app", "repoPath": "/app",
            "repoName": "app", "prompt": "", "baseLabel": "main", "baseCommit": "c0",
            "createdAtMs": 1,
            "contestants": [contestant("win"), contestant("loser-moved"), contestant("loser-same")],
        });
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| core.record_run(run));
            app.notice.set(String::new());
            app.keep_contestant("run-branch-move".into(), format!("ssh://box{winner}"), window, cx);
        });
        eventually(cx, "host losers prompt is shown", |cx| cx.has_pending_prompt());
        git(
            std::path::Path::new(&moved),
            &["commit", "-q", "--allow-empty", "-m", "late loser commit"],
        );
        let moved_oid = String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "refs/heads/loser-moved"])
                .current_dir(&clone)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        cx.simulate_prompt_answer("Delete with Branches");
        eventually(cx, "loser worktrees are deleted and moved branch is reported", |cx| {
            !std::path::Path::new(&moved).exists()
                && !std::path::Path::new(&same).exists()
                && view.read_with(cx, |app, _| {
                    app.notice.clone_text().is_some_and(|said| {
                        said.contains("loser-moved") && said.contains(BRANCH_MOVED_ERROR)
                    })
                })
        });
        let kept_oid = String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "refs/heads/loser-moved"])
                .current_dir(&clone)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        assert_eq!(kept_oid, moved_oid, "loser branch with late commit must be preserved");
        let same_branch = std::process::Command::new("git")
            .args(["branch", "--list", "loser-same"])
            .current_dir(&clone)
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&same_branch.stdout).trim().is_empty(),
            "unchanged loser branch should be deleted"
        );
    }
}
