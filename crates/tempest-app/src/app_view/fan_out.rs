//! Multi-agent fan-out in the main window: starting a run from the dialog,
//! comparing contestants in [`FanOutView`], opening an agent tab / since-trunk
//! diff / PR, keeping one contestant safely, and marking run worktrees lightly
//! in the sidebar.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::input::{InputState, TextareaState};
use gpui_kit::component::{Icon, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, SharedString, Window, div, px};
use parking_lot::Mutex;
use tempest_control::placement::{ContestantPlacer, ContestantWorktree};
use tempest_control::service::{Caller, Control, busy_doing, cut_short_message};
use tempest_control::types::LaunchAgentParams;
use tempest_core::archive_request::{
    ArchiveAnswer, ArchiveReport, ArchiveRequest, ArchiveVerdict, BusyTab, clean_changes_error,
    from_label, to_label,
};
use tempest_core::attention::Activity;
use tempest_core::fan_out::{
    CleanupDisposition, ContestantCleanupInput, ContestantSpec, FanOutContestant, FanOutRun,
    FanOutStore, MAX_CONTESTANTS, MIN_CONTESTANTS, WorktreeIdentity, plan_keep_cleanup, plan_run,
    reserve_agent_slots,
};
use tempest_core::host_worktrees::{self, HostRemoval, HostRunner};
use tempest_core::hosts::{HostFolder, parse_host_path};
use tempest_core::pane::{Pane, PaneNode, PaneTab};
use tempest_core::time::now_ms;
use tempest_core::types::AgentKind;
use tempest_core::vcs::{BaseSpec, BranchAt, SubmoduleWork};
use tempest_core::worktree::{UnsavedWork, Worktree, WorktreeManager, holds};
use tempest_hc::{HcTerminal, labels};
use tempest_term::hosted::is_remote;

use super::AppView;
use super::core::AppCore;
use super::dialogs::{Dialog, DialogState, FanOutBaseChoice, FanOutContestantRow};
use crate::fan_out_view::{ContestantLive, ContestantStatus, FanOutView, FanOutViewEvent};
use crate::theme;

/// Per-tab launch overrides (prompt, model, effort) used when a tab starts
/// locally without an already-launched herdr-core terminal.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct AgentLaunchOverride {
    pub prompt: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Claude only: launch `claude --teleport <session_id>`.
    pub teleport_session_id: Option<String>,
    /// Shell only: launch `ant beta:sessions connect <session_id>`.
    pub ant_connect_session_id: Option<String>,
}

enum ContestantAction {
    GoToAgent(Option<String>),
    OpenDiff,
    OpenPr,
}

/// Context carried through a "Keep this one" deletion queue so stale callbacks
/// never fire across run switches or after the chosen winner disappears.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct KeepContext {
    pub run_id: String,
    pub winner_path: String,
    pub winner_name: String,
    pub winner_identity: WinnerIdentity,
    /// Per-window generation (bumped on run switch or Compare close in this window).
    pub generation: u64,
    /// Process-wide per-run generation in `AppCore` (bumped whenever ANY window
    /// initiates Keep on `run_id`, invalidating stale Keep dialogs in other windows).
    pub run_generation: u64,
}

impl KeepContext {
    /// Whether the worktree that is kept is still among those here, which one on a
    /// host is not.
    pub fn winner_is_listed(&self, core: &AppCore) -> bool {
        matches!(self.winner_identity, WinnerIdentity::Host { .. })
            || core.worktrees.values().flatten().any(|wt| wt.path == self.winner_path)
    }

    /// Fails unless the worktree that is kept is still there, for before another one
    /// is deleted. Asks its host, so not on the main thread.
    pub fn check_winner(&self, client: Option<&tempest_hc::HcClient>) -> Result<(), String> {
        let is_there = match &self.winner_identity {
            WinnerIdentity::Local(identity) => Ok(identity.matches(Path::new(&self.winner_path))),
            WinnerIdentity::Host { machine, repo, branch, there } => match client {
                Some(client) => {
                    let (client, machine) = (client.clone(), machine.clone());
                    let runner = tempest_control::placement::HcRunner { client, machine };
                    host_worktrees::kept_contestant_at(&runner, repo, branch, there)
                        .map(|found| found.is_some())
                }
                None => Err("herdr-core is not running".to_owned()),
            },
        };
        let name = &self.winner_name;
        match is_there {
            Ok(true) => Ok(()),
            Ok(false) => {
                Err(format!("Stopped cleanup: kept worktree {name} is missing or was replaced."))
            }
            Err(error) => {
                Err(format!("Stopped cleanup: kept worktree {name} could not be checked: {error}"))
            }
        }
    }
}

/// How the kept contestant is known to still be the one kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum WinnerIdentity {
    /// A worktree here, by the identity recorded when it was made.
    Local(WorktreeIdentity),
    /// A worktree on a host: found there, at its path and on its branch,
    /// when Keep began. Its host is asked again before another one is deleted
    /// ([`KeepContext::check_winner`]).
    Host { machine: String, repo: String, branch: String, there: String },
}

impl WinnerIdentity {
    pub(super) fn matches(&self, path: &Path) -> bool {
        match self {
            WinnerIdentity::Local(identity) => identity.matches(path),
            // Not known without its host.
            WinnerIdentity::Host { .. } => true,
        }
    }
}

/// A losing contestant on a host, to be deleted there once confirmed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct HostLoser {
    pub path: String,
    pub name: String,
    pub machine: String,
    /// The main checkout there it is a worktree of.
    pub repo: String,
    /// Its absolute path there, as git has it.
    pub there: String,
    pub branch: Option<BranchAt>,
    pub has_uncommitted: Option<bool>,
    /// Whether a submodule or other repository in it has commits or stashes that
    /// are on no remote branch.
    pub submodules: Option<bool>,
}

/// What is asked before losing contestants on hosts are deleted there.
fn host_losers_question(winner: &str, losers: &[HostLoser]) -> String {
    let names: Vec<String> =
        losers.iter().map(|loser| format!("{} on {}", loser.name, loser.machine)).collect();
    let mut detail = vec![format!(
        "Kept {winner}. These contestants' worktrees are removed from their hosts: {}.",
        names.join(", ")
    )];
    let those = |may_lose: fn(&HostLoser) -> Option<bool>| {
        let found = losers.iter().filter(|loser| may_lose(loser) != Some(false));
        let names: Vec<&str> = found.map(|loser| loser.name.as_str()).collect();
        (!names.is_empty()).then(|| names.join(", "))
    };
    if let Some(dirty) = those(|loser| loser.has_uncommitted) {
        detail.push(format!("{dirty} may have uncommitted changes, which will be lost."));
    }
    if let Some(with_commits) = those(|loser| loser.submodules) {
        detail.push(format!(
            "Submodules or other repositories in {with_commits} may have commits or stashes that \
             are on no remote branch, which will be lost."
        ));
    }
    detail.join(" ")
}

/// One sibling worktree queued for user-confirmed deletion by "Keep this one".
/// Clean/dirty state and busy state are re-sampled freshly right before opening
/// each confirmation dialog so sequential deletions never act on stale snapshots.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct KeepDeleteCandidate {
    pub worktree: Worktree,
    pub expected_identity: WorktreeIdentity,
}

/// What is to be confirmed before a worktree is deleted: its uncommitted changes,
/// and the commits of submodules and other repositories in it (`submodules`).
fn keep_dirty_warning(has_uncommitted: Option<bool>, submodules: Option<bool>) -> Option<String> {
    let changes = match has_uncommitted {
        Some(false) => None,
        Some(true) => {
            Some("This worktree has uncommitted changes that will be permanently discarded.")
        }
        None => Some("Could not verify whether this worktree has uncommitted changes."),
    };
    let commits = match submodules {
        Some(false) => None,
        Some(true) => Some(
            "A submodule or other repository in it has commits or stashes that are on no remote branch, which will be deleted.",
        ),
        None => Some(
            "Whether a submodule or other repository in it has commits or stashes that are on no remote branch could not be told. Any will be deleted.",
        ),
    };
    let unsure = has_uncommitted.is_none() || submodules.is_none();
    let confirm = unsure.then_some("Confirm below before deleting.");
    let said: Vec<&str> = [changes, commits, confirm].into_iter().flatten().collect();
    (!said.is_empty()).then(|| said.join(" "))
}

/// Commands that leave the Compare Agent Runs view open (same rule as Worktree Manager).
pub(super) fn keeps_fan_out_view(command_id: &str) -> bool {
    matches!(
        command_id,
        "fan-out.compare"
            | "fan-out.start"
            | "palette.toggle"
            | "palette.files"
            | "palette.worktrees"
            | "palette.recent-files"
            | "find-in-files"
            | "replace-in-files"
            | "open-settings"
            | "console-log"
            | "notifications.toggle-silence"
            | "pr-auto-review.toggle"
            | "ticket-pickup.toggle"
            | "add-repo"
            | "clone-repo"
            | "create-repo"
            | "add-host"
            | "install-herdr-core"
            | "check-for-updates"
    )
}

impl AppCore {
    /// Number of live coding agents across all worktrees (primary trees,
    /// detached windows, and in-flight detached moves) that count toward the
    /// global concurrent-agent cap: idle and finished agents are left out
    /// (see [`tempest_core::fan_out::counts_toward_agent_cap`]).
    pub(super) fn active_agent_count(&self) -> usize {
        let hosted_live = self
            .hosted
            .values()
            .filter(|h| {
                matches!(h.kind.as_str(), "claude" | "codex" | "pi" | "antigravity" | "vibe")
                    && tempest_core::fan_out::counts_toward_agent_cap(h.state.as_deref())
            })
            .count();
        if self.host.is_some() {
            return hosted_live;
        }
        // Without herdr-core (TEMPEST_NO_DAEMON=1 or harness tests), count
        // hosted entries plus any live local agent tabs not already in hosted.
        let mut count = hosted_live;
        for (wt_path, tree) in self.all_trees() {
            for pane in tree.all_panes() {
                for tab in &pane.tabs {
                    if tab.kind.is_agent()
                        && tab.is_alive
                        && tab.terminal_id.as_deref().is_some_and(|id| {
                            !self.hosted.contains_key(id)
                                && self.terminals.contains_key(&(wt_path.to_owned(), id.to_owned()))
                        })
                    {
                        count += 1;
                    }
                }
            }
        }
        count
    }

    /// True if any live local coding agent in `worktree_path` is still running
    /// (working, awaiting input, unknown/hookless, or idle) in any window
    /// (primary or detached). Keep fails closed on live agents until the
    /// operator stops them, avoiding any list-to-kill race with concurrent input.
    pub(super) fn is_worktree_agent_busy(&self, worktree_path: &str) -> bool {
        // A host worktree's agents run there; one here never shares its path.
        let on_host = tempest_core::hosts::is_host_path(worktree_path);
        let hosted_live = self.hosted.values().any(|h| {
            (on_host || !h.address.contains('/'))
                && h.worktree == worktree_path
                && matches!(h.kind.as_str(), "claude" | "codex" | "pi" | "antigravity" | "vibe")
        });
        if hosted_live {
            return true;
        }
        if self.attention.active().into_iter().any(|agent| {
            agent.subject.worktree_path == worktree_path
                && matches!(agent.state, Activity::Working | Activity::NeedsInput)
        }) {
            return true;
        }
        // Any live local (non-hosted) agent terminal in this worktree (primary
        // or detached) has no hook state, so treat it as unsafe to delete while running.
        self.all_trees().into_iter().filter(|(wt, _)| *wt == worktree_path).any(|(_, tree)| {
            tree.all_panes().into_iter().any(|pane| {
                pane.tabs.iter().any(|tab| {
                    tab.kind.is_agent()
                        && tab.is_alive
                        && tab.terminal_id.as_deref().is_some_and(|id| {
                            !self.hosted.contains_key(id)
                                && self
                                    .terminals
                                    .contains_key(&(worktree_path.to_owned(), id.to_owned()))
                        })
                })
            })
        })
    }

    /// Why a losing contestant on an SSH host must be skipped right before its
    /// tabs are closed: a live coding agent (seen in the app or in a fresh
    /// herdr-core listing for its machine) or an editor with unsaved changes.
    fn host_loser_skip_reason(
        &self,
        loser: &HostLoser,
        terminals: Option<&[HcTerminal]>,
        cx: &App,
    ) -> Option<&'static str> {
        let by_git = tempest_core::hosts::host_path(&loser.machine, &loser.there);
        let by_git = by_git.as_deref().filter(|path| *path != loser.path);
        let mut paths = std::iter::once(loser.path.as_str()).chain(by_git);
        let agent_busy = paths.any(|path| {
            self.is_worktree_agent_busy(path)
                || terminals.is_some_and(|terminals| {
                    self.terminals_in(path, terminals).into_iter().any(|wt| {
                        wt.terminal
                            .labels
                            .get(labels::KIND)
                            .and_then(|kind| AgentKind::parse(kind))
                            .is_some()
                    })
                })
        });
        if agent_busy {
            return Some("its agent is running or busy.");
        }
        let mut paths = std::iter::once(loser.path.as_str()).chain(by_git);
        if paths.any(|path| self.has_unsaved_editors_in_worktree(path, cx)) {
            return Some("it has unsaved editor changes.");
        }
        None
    }

    /// The files with unsaved edits in memory in built-in editors belonging to
    /// `worktree_path` (in its primary tree, any detached window, or any open
    /// editor under that root): `(tab_id, path)`.
    pub(super) fn unsaved_editors_in_worktree(
        &self,
        worktree_path: &str,
        cx: &App,
    ) -> Vec<(String, String)> {
        let in_tabs: HashSet<&str> = self
            .all_trees()
            .into_iter()
            .filter(|(wt, _)| *wt == worktree_path)
            .flat_map(|(_, tree)| tree.all_panes())
            .flat_map(|pane| pane.tabs.iter().map(|tab| tab.id.as_str()))
            .collect();
        let wt_root = Path::new(worktree_path);
        let canon_wt = self.worktree_canon_cache.get(worktree_path);
        let mut unsaved: Vec<(String, String)> = self
            .editors
            .iter()
            .filter_map(|(tab_id, ed)| {
                let editor = ed.read(cx);
                let belongs = in_tabs.contains(tab_id.as_str())
                    || editor.path().starts_with(wt_root)
                    || canon_wt.is_some_and(|cw| {
                        editor.path().starts_with(cw)
                            || editor.canonical_path().is_some_and(|cf| cf.starts_with(cw))
                    });
                let path = || editor.path().to_string_lossy().into_owned();
                (editor.is_dirty() && belongs).then(|| (tab_id.clone(), path()))
            })
            .collect();
        let name = |path: &str| path.rsplit('/').next().unwrap_or_default().to_owned();
        unsaved.sort_by_cached_key(|(tab, path)| (name(path), tab.clone()));
        unsaved
    }

    /// True if any editor of [`Self::unsaved_editors_in_worktree`] is open.
    pub(super) fn has_unsaved_editors_in_worktree(&self, worktree_path: &str, cx: &App) -> bool {
        !self.unsaved_editors_in_worktree(worktree_path, cx).is_empty()
    }

    /// Build the live status snapshot for every contestant across all stored runs.
    pub(super) fn collect_contestant_live(&self) -> HashMap<String, ContestantLive> {
        let mut out = HashMap::new();
        for run in &self.fan_out_runs {
            for contestant in &run.contestants {
                if out.contains_key(&contestant.worktree_path) {
                    continue;
                }
                let path = &contestant.worktree_path;
                let is_here = self.worktrees.values().flatten().any(|wt| wt.path == *path);
                let folder = self.host_folders.find(path);
                let listed = is_here || folder.is_some();
                let host_branch = folder.and_then(|folder| folder.branch.clone());
                let host_repo = self.host_folders.repo_of(path).map(|repo| repo.path.clone());
                // One on a host may not be listed yet: the host is asked.
                let exists = listed || tempest_core::hosts::is_host_path(&contestant.worktree_path);
                let status = self
                    .contestant_status(&contestant.worktree_path, contestant.agent_id.as_deref());
                let checks_summary = self.cheap_checks_summary(&contestant.worktree_path);
                out.insert(
                    contestant.worktree_path.clone(),
                    ContestantLive {
                        status,
                        checks_summary,
                        worktree_exists: exists,
                        host_branch,
                        listed,
                        host_repo,
                    },
                );
            }
        }
        out
    }

    fn contestant_status(&self, worktree_path: &str, agent_id: Option<&str>) -> ContestantStatus {
        let hosted = agent_id.and_then(|id| self.hosted.get(id)).or_else(|| {
            self.hosted.values().find(|h| {
                h.worktree == worktree_path
                    && matches!(h.kind.as_str(), "claude" | "codex" | "pi" | "antigravity" | "vibe")
            })
        });
        let Some(hosted) = hosted else {
            return ContestantStatus::NotRunning;
        };
        match hosted.activity() {
            Some(Activity::NeedsInput) => ContestantStatus::NeedsInput,
            Some(Activity::Working) => ContestantStatus::Working,
            Some(Activity::DoneUnseen) => ContestantStatus::Done,
            Some(Activity::Idle) if hosted.turn > 0 => ContestantStatus::Done,
            Some(Activity::Idle) | None => ContestantStatus::Idle,
        }
    }

    /// Cheaply known GitHub check status from `pr_details`, if already fetched
    /// for this worktree. Never invents or guesses test results.
    fn cheap_checks_summary(&self, worktree_path: &str) -> Option<String> {
        let (_, detail) = self.pr_details.get(worktree_path)?;
        let detail = detail.as_ref()?;
        let total = detail.checks_passed.saturating_add(detail.checks_failed);
        if total == 0 {
            return None;
        }
        if detail.checks_failed > 0 {
            Some(format!(
                "PR checks: {} failing ({}/{} passed)",
                detail.checks_failed, detail.checks_passed, total
            ))
        } else {
            Some(format!("PR checks: {}/{} passed", detail.checks_passed, total))
        }
    }

    /// Merge a newly launched fan-out agent tab into `wt_path`'s pane tree
    /// without clobbering any already-adopted tab (in primary or detached
    /// windows), user-opened tabs, dirty editors, splits, or focus.
    pub(super) fn reconcile_fan_out_tab(
        &mut self,
        wt_path: String,
        tab: PaneTab,
        launch_override: Option<AgentLaunchOverride>,
        cx: &mut Context<Self>,
    ) {
        if let (Some(ov), Some(tid)) = (launch_override, tab.terminal_id.clone()) {
            self.launch_overrides.insert((wt_path.clone(), tid), ov);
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
        let pane = Pane::new(Some(tab));
        self.trees.insert(wt_path.clone(), PaneNode::Leaf(pane));
        self.save_tree(&wt_path, cx);
    }

    /// Reload `fan-out-runs.json` off the main thread so runs created via the
    /// `tempest run fan-out` CLI appear in every window seamlessly.
    pub(super) fn reload_fan_out_runs(&mut self, cx: &mut Context<Self>) {
        let paths = self.paths.clone();
        cx.spawn(async move |this, cx| {
            let store =
                cx.background_executor().spawn(async move { FanOutStore::load(&paths) }).await;
            let _ = this.update(cx, |this, cx| {
                if this.fan_out_runs != store.runs {
                    this.fan_out_runs = store.runs;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn remove_fan_out_run_record(&mut self, run_id: String, cx: &mut Context<Self>) {
        let paths = self.paths.clone();
        self.fan_out_runs.retain(|r| r.id != run_id);
        cx.spawn(async move |this, cx| {
            let updated = cx
                .background_executor()
                .spawn(async move {
                    FanOutStore::update_locked(&paths, |store| {
                        store.remove_run(&run_id);
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Ok(store) = updated {
                    this.fan_out_runs = store.runs;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// Check whether a worktree belongs to any fan-out run (for the toolbar jump pill).
    pub(super) fn fan_out_run_for_worktree(&self, worktree_path: &str) -> Option<(String, String)> {
        self.fan_out_runs
            .iter()
            .find(|r| r.contestants.iter().any(|c| c.worktree_path == worktree_path))
            .map(|r| (r.id.clone(), r.name.clone()))
    }
}

/// A worktree that the agent in it may have archived.
#[derive(Debug)]
enum Archivable {
    Here(Worktree),
    /// One on an SSH host, kept with its repository there.
    OnHost(HostFolder),
}

impl Archivable {
    fn path(&self) -> String {
        match self {
            Archivable::Here(worktree) => worktree.path.clone(),
            Archivable::OnHost(folder) => folder.worktree_path(),
        }
    }
}

/// What archiving a worktree would lose, as looked at in the background.
struct Looked {
    changes: Result<bool, String>,
    /// A submodule's, also where it could not be told whether there are any.
    commits: bool,
    on_host: Option<OnHost>,
}

/// Runs programs on one host only, whatever its name leads to later
/// ([`AppCore::bound_host_runner`]).
type HostRunnerOn = Arc<dyn HostRunner + Send + Sync>;

/// The rest of what there is to know of one on a host.
struct OnHost {
    /// The worktree that was looked at, by the path it is kept by.
    path: String,
    /// What it was looked at with, and is to be removed with.
    runner: HostRunnerOn,
    /// The path git has for it.
    at: String,
    /// How far the clock there is ahead of the one here, in milliseconds.
    clock_ahead: i64,
}

impl Looked {
    fn here(manager: &Mutex<WorktreeManager>, path: &str) -> Result<Looked, String> {
        // Not while the manager is locked: it can take a while to go through all
        // that is ignored.
        let target = manager.lock().sidebar_target(path);
        let target = target.ok_or_else(|| "the worktree is gone.".to_owned())?;
        // There may be some where that could not be told.
        let work = target.submodule_work();
        let commits = !matches!(work, Ok(SubmoduleWork { commits: false, .. }));
        let changes = match (target.has_uncommitted_changes(), work) {
            (Ok(true), _) | (_, Ok(SubmoduleWork { uncommitted: true, .. })) => Ok(true),
            (Ok(false), Ok(SubmoduleWork { uncommitted: false, .. })) => Ok(false),
            // Clean and bound off the UI thread so large stderr cannot stall
            // paint or dispatch.
            (Err(err), _) | (_, Err(err)) => Err(clean_changes_error(&err.0)),
        };
        Ok(Looked { changes, commits, on_host: None })
    }

    /// `kept` are the other folders on that host in the sidebar.
    fn on_host(
        folder: &HostFolder,
        kept: &[String],
        runner: HostRunnerOn,
    ) -> Result<Looked, String> {
        let clock_ahead = host_worktrees::clock_ahead(&*runner, now_ms()).map_err(|error| {
            format!("{} could not be asked about it ({error}).", folder.machine)
        })?;
        let repo = folder.repo.as_deref().unwrap_or_default();
        let kept: Vec<&str> = kept.iter().map(String::as_str).collect();
        let work = host_worktrees::work_to_lose(&*runner, repo, &folder.path, &kept)?;
        Ok(Looked {
            changes: work.changes.map_err(|error| clean_changes_error(&error)),
            commits: work.commits,
            on_host: Some(OnHost {
                path: folder.worktree_path(),
                runner,
                at: work.at,
                clock_ahead,
            }),
        })
    }
}

/// The machine a terminal's address is on, if that is not this Mac.
fn machine_of(address: &str) -> Option<&str> {
    address.split_once('/').map(|(machine, _)| machine)
}

/// An agent asking for the worktree it works in to be archived
/// (`archive_worktree`, `tempest_core::archive_request`). It asks and is
/// answered through labels on its own terminal; nothing is archived while
/// that would interrupt another tab or lose changes, until it has been told
/// of that and then says so.
impl AppCore {
    /// The agent in `terminal_id` asks for its worktree to be archived.
    /// `label` is the request as its terminal carries it.
    pub(super) fn archive_asked(&mut self, terminal_id: &str, label: &str, cx: &mut Context<Self>) {
        let Some(request) = from_label::<ArchiveRequest>(label) else {
            return;
        };
        // Still starting: the terminals are listed again when that is done.
        let (Some(host), Some(manager)) = (self.host.clone(), self.manager.clone()) else {
            return;
        };
        let Some(address) = self.hosted.get(terminal_id).map(|hosted| hosted.address.clone())
        else {
            return;
        };
        // Every change of a terminal's labels brings all of them again.
        let seen = self.archives_asked.insert(terminal_id.to_owned(), request.id);
        // What time a request from a host was made is by the clock there, which
        // is looked at with the worktree.
        let has_lapsed = !is_remote(&address) && request.has_lapsed(now_ms());
        if seen == Some(request.id) || has_lapsed {
            return;
        }
        let asked_from = address.clone();
        let worktree = self.archivable_worktree_of(terminal_id).and_then(|worktree| {
            let asked = match &worktree {
                Archivable::Here(_) => None,
                Archivable::OnHost(folder) => {
                    let runner: HostRunnerOn = Arc::new(self.bound_host_runner(&folder.machine)?);
                    let kept = self.host_folders.of(&folder.machine);
                    let kept = kept.filter(|other| other.path != folder.path);
                    Some((runner, kept.map(|other| other.path.clone()).collect::<Vec<_>>()))
                }
            };
            Ok((worktree, asked))
        });
        let (terminal_id, label) = (terminal_id.to_owned(), label.to_owned());
        let answering = self.archive_answering.entry(terminal_id.clone()).or_default().clone();
        cx.spawn(async move |this, cx| {
            let looked = match worktree {
                Ok((worktree, asked)) => {
                    let host = host.clone();
                    let machine = machine_of(&asked_from).map(str::to_owned);
                    cx.background_executor()
                        .spawn(async move {
                            let looked = match (worktree, asked) {
                                (Archivable::OnHost(folder), Some((runner, kept))) => {
                                    Looked::on_host(&folder, &kept, runner)?
                                }
                                (worktree, _) => Looked::here(&manager, &worktree.path())?,
                            };
                            // Last, so that it is as fresh as can be.
                            let terminals =
                                host.hosted_on(machine.as_deref()).map_err(|error| {
                                    format!(
                                        "what its tabs are doing could not be told ({}).",
                                        tempest_core::redact::without_secrets_in_plain_output(
                                            &error.to_string()
                                        )
                                        .trim()
                                    )
                                })?;
                            Ok((terminals, looked))
                        })
                        .await
                }
                Err(reason) => Err(reason),
            };
            let on_host = looked.as_ref().ok().and_then(|(_, looked)| looked.on_host.as_ref());
            let clock_ahead = on_host.map(|there| there.clock_ahead);
            let has_lapsed = move || match clock_ahead {
                Some(ahead) => request.has_lapsed_on_host(now_ms().saturating_add_signed(ahead)),
                None => request.has_lapsed(now_ms()),
            };
            // Decided and begun in one go: a tab that got busy in between
            // would be ended unasked. The answer follows. The asking terminal
            // may end before it is there, which says the same.
            let decide = |this: &mut AppCore, cx: &mut Context<AppCore>| {
                // It has asked again since, and this answer would take the place of
                // that one's. Also when this is that it could not be looked at, which
                // can take a while to turn out on a host.
                if this.archives_asked.get(&terminal_id).is_some_and(|last| *last != request.id) {
                    return None;
                }
                let refused =
                    |reason: String| Some((ArchiveVerdict::refused(reason), None, Vec::new()));
                let (terminals, looked) = match looked {
                    Ok(looked) => looked,
                    Err(reason) => return refused(reason),
                };
                let asking = terminals.iter().find(|terminal| terminal.address == asked_from);
                let asking = asking.map(|terminal| &terminal.labels);
                let asking = |name| asking.and_then(|labels| labels.get(name));
                // The agent stopped waiting, and was told that nothing came
                // of it, or has asked again since.
                if asking(labels::ARCHIVE) != Some(&label) || has_lapsed() {
                    return None;
                }
                // Answered before the app was last started: what was in the
                // way then may be gone, but the agent has been told no.
                let answered = asking(labels::ARCHIVE_ANSWER);
                let answered = answered.and_then(|label| from_label::<ArchiveAnswer>(label));
                if answered.is_some_and(|answer| answer.id == request.id) {
                    return None;
                }
                let worktree = match this.archivable_worktree_of(&terminal_id) {
                    Ok(worktree) => worktree,
                    Err(reason) => return refused(reason),
                };
                let path = worktree.path();
                // What git has there was asked of the one it was in then.
                let looked_at = looked.on_host.as_ref().map(|there| there.path.as_str());
                if looked_at.is_some_and(|looked_at| looked_at != path) {
                    return refused("its tab is in another worktree by now.".to_owned());
                }
                let busy = this.busy_tabs(&path, &asked_from, &terminals, cx);
                // The tool takes an answer off the terminal once it has read
                // it. While one is there, nobody was told what it says.
                let told = match asking(labels::ARCHIVE_ANSWER) {
                    None => {
                        let told = this.archives_told.get(&terminal_id);
                        let told = told.filter(|(address, _)| *address == asked_from);
                        told.map(|(_, report)| report.clone()).unwrap_or_default()
                    }
                    Some(_) => ArchiveReport::default(),
                };
                let now = now_ms();
                let (verdict, report) =
                    ArchiveVerdict::on(&request, &told, busy, looked.changes, looked.commits, now);
                if verdict != ArchiveVerdict::Archiving {
                    return Some((verdict, Some(report), Vec::new()));
                }
                let there = this.terminals_in(&path, &terminals);
                let there = there.into_iter().filter(|it| it.is_sure);
                let there: Vec<HcTerminal> = there.map(|it| it.terminal.clone()).collect();
                let changes = told.confirms_loss(&request, now);
                let submodules = told.confirms_submodules(&request, now);
                let (name, there) = match (worktree, looked.on_host) {
                    (Archivable::Here(worktree), _) => {
                        let name = worktree.label().to_owned();
                        // It is gone by the time its archive script writes something,
                        // so the user is told of that (`kept_notice`).
                        let work = UnsavedWork::Discard { changes, submodules };
                        this.archive_worktree_now(worktree, None, work, cx);
                        (name, there)
                    }
                    (Archivable::OnHost(folder), Some(OnHost { runner, at, .. })) => {
                        let name =
                            tempest_core::redact::without_secrets_in_plain_path(&folder.name);
                        let name = format!("{name} on {}", folder.machine);
                        let removal = HostRemoval::agreed(Some(changes), Some(submodules));
                        this.archive_host_worktree(folder, runner, at, removal, there, cx);
                        (name, Vec::new())
                    }
                    (Archivable::OnHost(_), None) => {
                        return refused("its tab is in another worktree by now.".to_owned());
                    }
                };
                this.show_notice(format!("Archiving {name}, as an agent in it asked."), cx);
                Some((verdict, None, there))
            };
            let decided = this.update(cx, |this, cx| {
                let decided = decide(this, cx);
                // Only the report of the last answer counts, and a refusal has none.
                // From here on: it can ask again before this answer is known to be
                // there.
                if decided.is_some() {
                    this.archives_told.remove(&terminal_id);
                }
                decided
            });
            let Ok(Some((verdict, report, there))) = decided else {
                return;
            };
            let answered_at = address.clone();
            let answered = cx
                .background_executor()
                .spawn(async move {
                    // Once more: it can have asked again, and been answered, since
                    // this was decided. Every answer to it is written under this
                    // lock, so that of a newer request comes after this one or is
                    // seen here.
                    let writing = answering.lock();
                    let still_asks = host.client().get(&address).is_ok_and(|now| {
                        let now = now.labels.get(labels::ARCHIVE);
                        let now = now.and_then(|label| from_label::<ArchiveRequest>(label));
                        now.is_none_or(|now| now.id == request.id)
                    });
                    let answer = to_label(&ArchiveAnswer { id: request.id, verdict });
                    let answer = BTreeMap::from([(labels::ARCHIVE_ANSWER.to_owned(), answer)]);
                    let answered = still_asks && host.client().label(&address, &answer).is_ok();
                    drop(writing);
                    // Archiving ends the terminals of open tabs. One whose
                    // worktree has not been shown since the app started has no
                    // tab yet, and one from before a rename is not found by the
                    // new path: neither is to run on in a folder that is gone.
                    for terminal in there {
                        let _ = host.end(&terminal);
                    }
                    // Later than this the agent may have stopped waiting.
                    answered && !has_lapsed()
                })
                .await;
            if let Some(report) = report.filter(|_| answered) {
                let told = (answered_at, report);
                let _ =
                    this.update(cx, |this, _| this.archive_told(&terminal_id, request.id, told));
            }
        })
        .detach();
    }

    /// The answer to `request` is on its terminal, at the address and with the report
    /// that are `told`. That does not count
    /// if it has asked again by now: the terminal may have been looked at for that
    /// before this answer was there, and so not show that it was never read. An agent
    /// that has ended asks nothing more.
    fn archive_told(&mut self, terminal_id: &str, request: u64, told: (String, ArchiveReport)) {
        if self.archives_asked.get(terminal_id) == Some(&request) {
            self.archives_told.insert(terminal_id.to_owned(), told);
        }
    }

    /// The worktree a terminal is in, if it is one that can be archived;
    /// otherwise why not.
    fn archivable_worktree_of(&self, terminal_id: &str) -> Result<Archivable, String> {
        let hosted = self.hosted.get(terminal_id);
        let machine = hosted.and_then(|hosted| machine_of(&hosted.address));
        let path = match self.tabs_by_terminal(machine).get(terminal_id) {
            Some((path, _)) => (*path).to_owned(),
            None => hosted.map(|hosted| hosted.worktree.clone()).unwrap_or_default(),
        };
        if let Some(machine) = machine {
            return self.archivable_on_host(machine, &path);
        }
        let all = || self.worktrees.values().flatten();
        let Some(worktree) = all().find(|worktree| worktree.path == path) else {
            return Err("this is not a worktree Tempest keeps on this Mac.".to_owned());
        };
        if worktree.path == worktree.repo_path {
            return Err("this is the repository's own folder, not a worktree of it.".to_owned());
        }
        let inside: Vec<String> = all()
            .filter(|other| holds(&worktree.path, &other.path))
            .map(|other| tempest_core::redact::without_secrets_in_plain_path(&other.name))
            .collect();
        if !inside.is_empty() {
            return Err(format!(
                "it holds other worktrees ({}). Those have to be archived first.",
                inside.join(", ")
            ));
        }
        Ok(Archivable::Here(worktree.clone()))
    }

    /// [`Self::archivable_worktree_of`] for a terminal on `machine`. Only a folder
    /// on that machine, whatever its label says. What git says of it is asked
    /// there ([`host_worktrees::work_to_lose`]).
    fn archivable_on_host(&self, machine: &str, path: &str) -> Result<Archivable, String> {
        let folder = self.host_folders.find(path).filter(|folder| folder.machine == machine);
        let Some(folder) = folder.filter(|folder| folder.repo.is_some()) else {
            return Err(format!("this is not a worktree Tempest keeps on {machine}."));
        };
        if self.host_folders.is_main_checkout(folder) {
            return Err("this is the repository's own folder, not a worktree of it.".to_owned());
        }
        // One that leads there by a link is found when the host is asked.
        let inside = self.host_folders.of(machine);
        let inside: Vec<&str> = inside
            .filter(|other| holds(&folder.path, &other.path))
            .map(|other| other.path.as_str())
            .collect();
        if !inside.is_empty() {
            return Err(host_worktrees::holds_kept_folders(&inside));
        }
        Ok(Archivable::OnHost(folder.clone()))
    }

    /// Each terminal on this Mac, or on `machine`, that has a tab, with the
    /// worktree the tab is in and what it is called. A worktree not opened since
    /// the app started has its tabs only in the saved session. Tabs in folders
    /// of other machines are left out: a terminal there may have the same id.
    fn tabs_by_terminal(&self, machine: Option<&str>) -> HashMap<&str, (&str, &str)> {
        let unopened = self.session.iter().flat_map(|session| session.all_pane_states());
        let unopened = unopened.filter(|(path, _)| !self.trees.contains_key(*path)).flat_map(
            |(path, tree)| {
                tree.tabs().into_iter().filter_map(move |tab| {
                    Some((tab.terminal_id.as_deref()?, (path, tab.label.as_str())))
                })
            },
        );
        let open = self.all_trees().into_iter().flat_map(|(path, tree)| {
            tree.all_panes().into_iter().flat_map(|pane| &pane.tabs).filter_map(move |tab| {
                Some((tab.terminal_id.as_deref()?, (path, tab.label.as_str())))
            })
        });
        unopened
            .chain(open)
            .filter(|(_, (path, _))| parse_host_path(path).map(|(there, _)| there) == machine)
            .collect()
    }

    /// Whether this is the terminal a tab with `id` shows: another on its machine can
    /// have the same ID. `false` if that cannot be told.
    fn is_hosted(&self, id: &str, terminal: &HcTerminal, terminals: &[HcTerminal]) -> bool {
        let machine = machine_of(&terminal.address);
        let hosted = self.hosted.get(id).map(|hosted| hosted.address.as_str());
        match hosted.filter(|address| machine_of(address) == machine) {
            Some(address) => address == terminal.address,
            // The app has none there, or only knows of the one elsewhere.
            None => {
                let has_id = |it: &&HcTerminal| {
                    machine_of(&it.address) == machine
                        && it.labels.get(labels::TERMINAL).is_some_and(|it| it == id)
                };
                terminals.iter().filter(has_id).count() == 1
            }
        }
    }

    /// The terminals that belong to a worktree, on the machine it is on. A terminal's
    /// tab says which worktree that is; only one without a tab is taken at its label's
    /// word, as a renamed worktree's terminals keep the old path there, which another
    /// worktree may have by now.
    fn terminals_in<'a>(
        &self,
        path: &str,
        terminals: &'a [HcTerminal],
    ) -> Vec<WorktreeTerminal<'a>> {
        let machine = parse_host_path(path).map(|(machine, _)| machine);
        let tabs = self.tabs_by_terminal(machine);
        terminals
            .iter()
            .filter(|terminal| machine_of(&terminal.address) == machine)
            .filter_map(|terminal| {
                let label = |name| terminal.labels.get(name).map(String::as_str);
                let id = label(labels::TERMINAL)?;
                let is_hosted = self.is_hosted(id, terminal, terminals);
                let tab = tabs.get(id);
                let is_labelled = label(labels::WORKTREE) == Some(path);
                let (is_in, is_sure, name) = match tab {
                    Some((worktree, name)) if is_hosted => (*worktree == path, true, Some(*name)),
                    // The tab shows another with its ID. This one can be in either.
                    Some((worktree, _)) => {
                        let has_tab = *worktree == path;
                        (has_tab || is_labelled, has_tab && is_labelled, label(labels::LABEL))
                    }
                    None => (is_labelled, true, label(labels::LABEL)),
                };
                let name = name.filter(|name| !name.is_empty()).or(label(labels::KIND));
                let name = name.unwrap_or_default().to_owned();
                is_in.then_some(WorktreeTerminal { id, name, terminal, is_hosted, is_sure })
            })
            .collect()
    }

    /// What archiving `path` would interrupt, other than in the terminal
    /// at `asking`, which asks for it: agents and commands in its tabs, scripts in
    /// its Run pane, and editors with unsaved changes. Each comes with the address
    /// of its terminal, which no other has, or the ID of its script or editor.
    fn busy_tabs(
        &self,
        path: &str,
        asking: &str,
        terminals: &[HcTerminal],
        cx: &App,
    ) -> Vec<(String, BusyTab)> {
        let scripts = self.running_scripts(path, cx);
        let is_script = |id: &str| scripts.iter().any(|(script, _)| script == id);
        let (mut ids, mut tabs): (Vec<String>, Vec<BusyTab>) = self
            .terminals_in(path, terminals)
            .into_iter()
            .filter(|it| it.terminal.address != asking)
            // On a host these have a terminal in herdr-core too.
            .filter(|it| !(it.is_hosted && is_script(it.id)))
            .filter_map(|WorktreeTerminal { id, name, terminal, .. }| {
                let kind = terminal.labels.get(labels::KIND).map(String::as_str);
                let agent_id = kind.and_then(AgentKind::parse).map(|_| id.to_owned());
                let doing = busy_doing(terminal)?;
                Some((terminal.address.clone(), BusyTab { label: name, agent_id, doing }))
            })
            .unzip();
        for (id, label) in scripts {
            ids.push(id);
            tabs.push(BusyTab { label, agent_id: None, doing: "running a script".to_owned() });
        }
        // The folders a file is in can tell that its name is a secret, or one in a tab.
        let unsaved = self.unsaved_editors_in_worktree(path, cx);
        let files = unsaved.iter().map(|(_, file)| file.as_str());
        let told = BusyTab::secrets_in(&tabs, &files.chain([path]).collect::<Vec<_>>());
        for (id, file) in &unsaved {
            ids.push(id.clone());
            tabs.push(BusyTab {
                label: told.hide_in_name_of(file),
                agent_id: None,
                doing: "holding unsaved changes".to_owned(),
            });
        }
        ids.into_iter().zip(tabs.iter().map(|tab| tab.without_secrets(&told))).collect()
    }
}

/// A terminal that belongs to a worktree.
struct WorktreeTerminal<'a> {
    id: &'a str,
    /// What its tab is called.
    name: String,
    terminal: &'a HcTerminal,
    /// Whether it is the one its tab shows, and not another with its ID.
    is_hosted: bool,
    /// Whether it ends with the worktree: one that may be in another is only told of.
    is_sure: bool,
}

impl AppView {
    /// Open the "Run with Several Agents" dialog for `repo_id` (or the selected
    /// worktree's repository). Refuses clearly on SSH host folders.
    pub(super) fn open_fan_out_dialog(
        &mut self,
        repo_id: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if repo_id.is_none() && self.selected_host().is_some() {
            self.notice.set(
                "Running several agents at once is not supported on SSH host folders.".to_owned(),
            );
            cx.notify();
            return;
        }
        let (current_worktree, repo, manager) = {
            let core = self.core.read(cx);
            let current_worktree = self.selected.as_deref().and_then(|path| {
                core.worktrees.values().flatten().find(|wt| wt.path == path).cloned()
            });
            let repo = match repo_id {
                Some(id) => core.repos.iter().find(|r| r.id == id).cloned(),
                None => current_worktree
                    .as_ref()
                    .and_then(|wt| core.repos.iter().find(|r| r.path == wt.repo_path).cloned())
                    .or_else(|| core.repos.first().cloned()),
            };
            (current_worktree, repo, core.manager.clone())
        };
        let Some(repo) = repo else {
            self.notice.set("Add a repository first to run several agents.".to_owned());
            cx.notify();
            return;
        };
        let current_for_repo = current_worktree.filter(|wt| wt.repo_path == repo.path);

        let prompt = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Describe the task to send to every contestant…")
        });
        let name = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Optional run name (derived from prompt)")
        });
        let branch = cx.new(|cx| InputState::new(window, cx).placeholder("Branch or ref"));

        let make_row =
            |agent: AgentKind, window: &mut Window, cx: &mut Context<Self>| FanOutContestantRow {
                agent,
                model: cx.new(|cx| InputState::new(window, cx).placeholder("default model")),
                effort: cx.new(|cx| InputState::new(window, cx).placeholder("effort")),
            };
        let contestants = ContestantSpec::defaults()
            .into_iter()
            .map(|spec| make_row(spec.agent, window, cx))
            .collect();

        let repo_id = repo.id.clone();
        self.open_dialog(
            Dialog::FanOut {
                repo,
                prompt,
                name,
                base_choice: FanOutBaseChoice::Trunk,
                branch,
                branches: Vec::new(),
                current_worktree: current_for_repo,
                contestants,
                scroll: gpui_kit::ScrollHandle::new(),
            },
            window,
            cx,
        );

        let Some(manager) = manager else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let listed = {
                let repo_id = repo_id.clone();
                cx.background_executor()
                    .spawn(async move { manager.lock().branches(&repo_id) })
                    .await
            };
            let _ = this.update(cx, |this, cx| {
                if let Some(DialogState { dialog: Dialog::FanOut { repo, branches, .. }, .. }) =
                    &mut this.dialog
                    && repo.id == repo_id
                {
                    *branches = listed;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn fan_out_add_contestant(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(DialogState { busy: false, dialog: Dialog::FanOut { contestants, .. }, .. }) =
            &self.dialog
        else {
            return;
        };
        if contestants.len() >= MAX_CONTESTANTS {
            return;
        }
        let next_agent = match contestants.len() {
            0 => AgentKind::Claude,
            1 => AgentKind::Codex,
            2 => AgentKind::Antigravity,
            3 => AgentKind::Vibe,
            4 => AgentKind::Pi,
            _ => AgentKind::Claude,
        };
        let row = FanOutContestantRow {
            agent: next_agent,
            model: cx.new(|cx| InputState::new(window, cx).placeholder("default model")),
            effort: cx.new(|cx| InputState::new(window, cx).placeholder("effort")),
        };
        if let Some(DialogState { dialog: Dialog::FanOut { contestants, .. }, .. }) =
            &mut self.dialog
        {
            contestants.push(row);
            cx.notify();
        }
    }

    pub(super) fn fan_out_remove_contestant(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(DialogState { busy: false, dialog: Dialog::FanOut { contestants, .. }, .. }) =
            &mut self.dialog
            && contestants.len() > MIN_CONTESTANTS
            && index < contestants.len()
        {
            contestants.remove(index);
            cx.notify();
        }
    }

    /// Validate and execute a `Dialog::FanOut` submission off the main thread.
    pub(super) fn submit_fan_out_dialog(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let (manager, live_mode, host, paths, hook_binary, snapshot_running_agents, max_concurrent) = {
            let core = self.core.read(cx);
            (
                core.manager.clone(),
                core.live,
                core.host.clone(),
                core.paths.clone(),
                core.hook_binary.clone(),
                core.active_agent_count(),
                core.config.max_concurrent_agents,
            )
        };
        let Some(manager) = manager else {
            return;
        };
        if live_mode && host.is_none() {
            return self.fail_dialog(
                "Running several agents in parallel requires herdr-core (hc). Start Tempest with herdr-core enabled to use fan-out.",
                cx,
            );
        }
        let (dialog_id, repo, prompt_text, explicit_name, base_spec, specs, current_worktree) = {
            let Some(state) = &self.dialog else {
                return;
            };
            let Dialog::FanOut {
                repo,
                prompt,
                name,
                base_choice,
                branch,
                current_worktree,
                contestants,
                ..
            } = &state.dialog
            else {
                return;
            };
            let prompt_text = prompt.read(cx).value().to_string();
            let name_text = name.read(cx).value().trim().to_owned();
            let explicit_name = (!name_text.is_empty()).then_some(name_text);
            let base_spec = match base_choice {
                FanOutBaseChoice::Trunk => BaseSpec::Trunk,
                FanOutBaseChoice::CurrentHead => BaseSpec::CurrentHead,
                FanOutBaseChoice::Branch => {
                    let b = branch.read(cx).value().trim().to_owned();
                    if b.is_empty() || b.starts_with('-') || b.chars().any(char::is_control) {
                        return self.fail_dialog("Invalid branch or ref name", cx);
                    }
                    // Treat explicit Branch / ref input literally so branches named
                    // "trunk" or "head" are not hijacked as CLI aliases.
                    BaseSpec::Ref(b)
                }
            };
            let specs: Vec<ContestantSpec> = contestants
                .iter()
                .map(|row| {
                    ContestantSpec::new(
                        row.agent,
                        Some(row.model.read(cx).value().to_string()),
                        Some(row.effort.read(cx).value().to_string()),
                    )
                })
                .collect();
            (
                state.id,
                repo.clone(),
                prompt_text,
                explicit_name,
                base_spec,
                specs,
                current_worktree.clone(),
            )
        };

        let existing_wt: Vec<String> = self
            .core
            .read(cx)
            .worktrees
            .get(&repo.id)
            .map(|list| list.iter().map(|wt| wt.name.clone()).collect())
            .unwrap_or_default();

        // Fail fast on obvious validation / cap errors before spinning up background work.
        if let Err(err) = plan_run(
            &prompt_text,
            explicit_name.as_deref(),
            base_spec.clone(),
            specs.clone(),
            &existing_wt,
            &[],
            snapshot_running_agents,
            max_concurrent,
        ) {
            return self.fail_dialog(err.to_string(), cx);
        }

        if let Some(state) = &mut self.dialog {
            state.busy = true;
            state.error = None;
        }
        cx.notify();

        let current_path = current_worktree.map(|wt| PathBuf::from(wt.path));

        struct FanOutOutcome {
            repo_id: String,
            worktrees: Option<Vec<Worktree>>,
            all_runs: Option<Vec<FanOutRun>>,
            created_tabs: Vec<(String, PaneTab, Option<AgentLaunchOverride>)>,
            cleared_pr_checkouts: Vec<(String, std::time::Instant)>,
            result: Result<FanOutRun, String>,
        }

        let core_entity = self.core.clone();
        let origin_handle = self.window_handle;
        let origin_view = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let plan_and_base = (|| -> Result<_, String> {
                        let mgr = manager.lock();
                        let existing_worktrees: Vec<String> =
                            mgr.worktrees(&repo.id).into_iter().map(|wt| wt.name).collect();
                        let existing_branches = mgr.branches(&repo.id);
                        // Validate names and contestant count before acquiring the
                        // cross-process reservation lock (the authoritative live
                        // count is sampled INSIDE `reserve_agent_slots` under lock).
                        let plan = plan_run(
                            &prompt_text,
                            explicit_name.as_deref(),
                            base_spec,
                            specs,
                            &existing_worktrees,
                            &existing_branches,
                            0,
                            max_concurrent,
                        )
                        .map_err(|e| e.to_string())?;
                        let resolved = mgr
                            .resolve_base(&repo.id, &plan.base, current_path.as_deref())
                            .map_err(|e| e.0)?;
                        Ok((plan, resolved))
                    })();
                    let (plan, resolved_base) = match plan_and_base {
                        Ok(pair) => pair,
                        Err(err) => {
                            return FanOutOutcome {
                                repo_id: repo.id,
                                worktrees: None,
                                all_runs: None,
                                created_tabs: Vec::new(),
                                cleared_pr_checkouts: Vec::new(),
                                result: Err(err),
                            };
                        }
                    };

                    let mut reservation = match reserve_agent_slots(
                        &paths,
                        plan.contestants.len(),
                        max_concurrent,
                        || {
                            if let Some(session_host) = &host {
                                let caller = Caller {
                                    agent_id: None,
                                    worktree_path: None,
                                    cwd: repo.path.clone(),
                                    hc_terminal: None,
                                    host: None,
                                };
                                let control = Control::new(
                                    session_host.client().clone(),
                                    paths.clone(),
                                    caller,
                                );
                                control.active_agent_count().map_err(|err| err.message)
                            } else {
                                Ok(snapshot_running_agents)
                            }
                        },
                    ) {
                        Ok(guard) => guard,
                        Err(err) => {
                            return FanOutOutcome {
                                repo_id: repo.id,
                                worktrees: None,
                                all_runs: None,
                                created_tabs: Vec::new(),
                                cleared_pr_checkouts: Vec::new(),
                                result: Err(err.to_string()),
                            };
                        }
                    };

                    // Fail before side effects if `fan-out-runs.json` is corrupt.
                    if let Err(err) = FanOutStore::load_strict(&paths) {
                        return FanOutOutcome {
                            repo_id: repo.id,
                            worktrees: None,
                            all_runs: None,
                            created_tabs: Vec::new(),
                            cleared_pr_checkouts: Vec::new(),
                            result: Err(format!("Cannot start fan-out run: {err}")),
                        };
                    }

                    let mut run = FanOutRun {
                        id: uuid::Uuid::new_v4().to_string(),
                        name: plan.run_name,
                        repo_id: repo.id.clone(),
                        repo_path: repo.path.clone(),
                        repo_name: repo.name.clone(),
                        prompt: plan.prompt.clone(),
                        base_label: resolved_base.label,
                        base_commit: resolved_base.commit.clone(),
                        created_at_ms: tempest_core::time::now_ms(),
                        kept_worktree_path: None,
                        contestants: Vec::with_capacity(plan.contestants.len()),
                    };
                    let mut created_tabs: Vec<(String, PaneTab, Option<AgentLaunchOverride>)> =
                        Vec::new();
                    let mut cleared_pr_checkouts: Vec<(String, std::time::Instant)> = Vec::new();
                    let mut latest_runs: Option<Vec<FanOutRun>> = None;
                    // What was said of each contestant that may be running
                    // although its launch failed.
                    let total_contestants = plan.contestants.len();
                    let mut unsure: Vec<String> = Vec::new();
                    let mut run_secrets = tempest_core::redact::CollectedSecrets::default();
                    let mut raw_contestant_errors: Vec<(Option<String>, Option<String>)> =
                        Vec::with_capacity(total_contestants);
                    let mut contestant_may_be_running: Vec<bool> =
                        Vec::with_capacity(total_contestants);

                    let mcp_binary = hook_binary
                        .as_deref()
                        .and_then(|hook| Some(hook.parent()?.join("tempest")))
                        .filter(|p| p.is_file());

                    // Each contestant goes where there is room: this Mac
                    // until it is busy, then a host with the base commit that
                    // the repository's settings allow.
                    let (placement_config, origin, settings) = {
                        let mgr = manager.lock();
                        (
                            mgr.config().placement.clone().unwrap_or_default(),
                            mgr.origin_url(&repo.path),
                            mgr.repo_settings(&repo.path),
                        )
                    };
                    let prepare_script = settings.prepare_script;
                    let allowed_hosts = settings.automatic_hosts.unwrap_or_default();
                    let placed_by = host.as_ref().filter(|_| repo.can_have_host_worktrees());
                    let placer = placed_by.map(|session_host| {
                        ContestantPlacer::new(
                            session_host.client(),
                            &paths,
                            placement_config,
                            allowed_hosts,
                            &repo.path,
                            origin,
                            &resolved_base.commit,
                        )
                    });

                    for (idx, planned) in plan.contestants.into_iter().enumerate() {
                        reservation.touch();
                        let make_here = || {
                            manager
                                .lock()
                                .create_worktree_at(
                                    &repo.id,
                                    &planned.worktree_name,
                                    &planned.branch_name,
                                    &resolved_base.commit,
                                )
                                .map_err(|err| err.0)
                        };
                        let created = match &placer {
                            Some(placer) => placer.create(
                                &planned.worktree_name,
                                &planned.branch_name,
                                &prepare_script,
                                make_here,
                            ),
                            None => make_here().map(ContestantWorktree::here),
                        };
                        let created = match created {
                            Ok(created) => created,
                            Err(err) => {
                                let (_, create_secrets) =
                                    tempest_core::redact::without_secrets_in_output_collecting(
                                        &err,
                                    );
                                run_secrets.merge_from(create_secrets);
                                let stripped =
                                    tempest_core::browser::snapshot::strip_terminal_escapes(&err);
                                if stripped != err {
                                    let (_, stripped_secrets) =
                                        tempest_core::redact::without_secrets_in_output_collecting(
                                            &stripped,
                                        );
                                    run_secrets.merge_from(stripped_secrets);
                                }
                                if !run.contestants.is_empty() {
                                    run.redact_secrets_from_raw(
                                        &raw_contestant_errors,
                                        &run_secrets,
                                    );
                                    unsure = run.uncertain_launch_warnings(
                                        &contestant_may_be_running,
                                        &run_secrets,
                                    );
                                    if let Ok(store) =
                                        FanOutStore::checkpoint_run(&paths, run.clone(), false)
                                    {
                                        latest_runs = Some(store.runs);
                                    }
                                }
                                let err =
                                    tempest_core::redact::without_secrets_in_plain_output_with_known_and_extra(
                                        &err,
                                        &[],
                                        &run_secrets,
                                    );
                                let worktrees = (!run.contestants.is_empty())
                                    .then(|| manager.lock().worktrees(&repo.id));
                                return FanOutOutcome {
                                    repo_id: repo.id,
                                    worktrees,
                                    all_runs: latest_runs,
                                    created_tabs,
                                    cleared_pr_checkouts,
                                    result: Err(cut_short_message(err, &unsure)),
                                };
                            }
                        };
                        run_secrets.merge_from(created.prepare_secrets.clone());
                        if let Some(at) = created.pr_checkout_cleared_at {
                            cleared_pr_checkouts.push((created.worktree_path.clone(), at));
                        }

                        let (
                            agent_id,
                            raw_launch_error,
                            agent_may_be_running,
                            prestarted,
                            launch_override,
                        ) = if let Some(session_host) = &host {
                            // Live app with herdr-core: launch through the exact same
                            // `Control::launch` path so hooks, MCP, keychain env vars,
                            // and labels match every other agent and all contestants
                            // start working immediately in parallel.
                            let caller = Caller {
                                agent_id: None,
                                worktree_path: Some(created.worktree_path.clone()),
                                cwd: created.worktree_path.clone(),
                                hc_terminal: None,
                                host: None,
                            };
                            let mut control =
                                Control::new(session_host.client().clone(), paths.clone(), caller);
                            control.hook_binary = hook_binary.clone();
                            control.mcp_binary = mcp_binary.clone();
                            control.mcp_hint = mcp_binary.is_some();
                            match control.launch(LaunchAgentParams {
                                agent: Some(planned.spec.agent),
                                prompt: Some(created.prompt(repo.vcs_type, &plan.prompt)),
                                worktree: Some(created.worktree_path.clone()),
                                cwd_fallback: None,
                                model: planned.spec.model.clone(),
                                effort: planned.spec.effort.clone(),
                                plan_mode: false,
                                label: Some(planned.tab_label.clone()),
                                focus: false,
                                from_agent_id: None,
                                no_header: true,
                                ..Default::default()
                            }) {
                                Ok(launched) => {
                                    reservation.consume_one();
                                    (Some(launched.id), None, false, true, None)
                                }
                                Err(mut err) => {
                                    run_secrets.merge_from(err.take_collected_secrets());
                                    let (_, msg_secrets) =
                                        tempest_core::redact::without_secrets_in_output_collecting(
                                            &err.message,
                                        );
                                    run_secrets.merge_from(msg_secrets);
                                    (None, Some(err.message), err.agent_may_be_running, false, None)
                                }
                            }
                        } else {
                            // Harness tests (`live_mode = false`): allocate the tab's
                            // terminal id without spawning a real agent.
                            reservation.consume_one();
                            let id = uuid::Uuid::new_v4().to_string();
                            let ov = live_mode.then(|| AgentLaunchOverride {
                                prompt: Some(plan.prompt.clone()),
                                model: planned.spec.model.clone(),
                                effort: planned.spec.effort.clone(),
                                ..Default::default()
                            });
                            (Some(id), None, false, false, ov)
                        };

                        if let Some(tid) = &agent_id {
                            let mut tab = PaneTab::new(
                                planned.spec.agent.to_pane_tab_kind(),
                                planned.tab_label.clone(),
                            );
                            tab.terminal_id = Some(tid.clone());
                            tab.reattach = prestarted;
                            created_tabs.push((
                                created.worktree_path.clone(),
                                tab,
                                launch_override,
                            ));
                        }

                        raw_contestant_errors
                            .push((created.prepare_error.clone(), raw_launch_error.clone()));
                        contestant_may_be_running.push(agent_may_be_running);
                        let contestant = FanOutContestant {
                            host_repo: created.host_repo,
                            id: uuid::Uuid::new_v4().to_string(),
                            agent: planned.spec.agent,
                            model: planned.spec.model,
                            effort: planned.spec.effort,
                            worktree_id: created.worktree_id,
                            worktree_name: created.worktree_name,
                            worktree_path: created.worktree_path,
                            worktree_identity: created.identity,
                            branch_name: planned.branch_name,
                            agent_id,
                            prepare_error: created.prepare_error,
                            launch_error: raw_launch_error,
                            worktree_include: created.include_report,
                        };

                        let is_initial = run.contestants.is_empty();
                        run.contestants.push(contestant);
                        run.redact_secrets_from_raw(&raw_contestant_errors, &run_secrets);
                        unsure =
                            run.uncertain_launch_warnings(&contestant_may_be_running, &run_secrets);

                        // Checkpoint after each contestant under lock, preserving
                        // any concurrent Keep selection or removal. Intermediate
                        // checkpoints withhold contestant errors so a bare token
                        // is never written before later contestants contribute
                        // their secrets.
                        let is_final = idx + 1 == total_contestants;
                        let to_checkpoint =
                            if is_final { run.clone() } else { run.without_contestant_errors() };
                        match FanOutStore::checkpoint_run(&paths, to_checkpoint, is_initial) {
                            Ok(store) => latest_runs = Some(store.runs),
                            Err(err) => {
                                let worktrees = Some(manager.lock().worktrees(&repo.id));
                                return FanOutOutcome {
                                    repo_id: repo.id,
                                    worktrees,
                                    all_runs: latest_runs,
                                    created_tabs,
                                    cleared_pr_checkouts,
                                    result: Err(cut_short_message(
                                        format!("Could not save run record: {err}"),
                                        &unsure,
                                    )),
                                };
                            }
                        }
                    }

                    run.redact_secrets_with_extra(&run_secrets);
                    let worktrees = Some(manager.lock().worktrees(&repo.id));
                    FanOutOutcome {
                        repo_id: repo.id,
                        worktrees,
                        all_runs: latest_runs,
                        created_tabs,
                        cleared_pr_checkouts,
                        result: Ok(run),
                    }
                })
                .await;

            // Always reconcile shared process-wide state directly on `AppCore`
            // even if the originating window was closed while fan-out was running.
            let reconciled = outcome.worktrees.is_some()
                || outcome.all_runs.is_some()
                || !outcome.created_tabs.is_empty();
            let created_tabs = outcome.created_tabs;
            let cleared_pr_checkouts = outcome.cleared_pr_checkouts;
            let worktrees = outcome.worktrees;
            let all_runs = outcome.all_runs;
            let repo_id = outcome.repo_id;
            core_entity.update(cx, |core, cx| {
                if let Some(worktrees) = worktrees {
                    core.worktrees.insert(repo_id, worktrees);
                }
                if let Some(all_runs) = all_runs {
                    core.fan_out_runs = all_runs;
                }
                for (wt_path, at) in cleared_pr_checkouts {
                    core.pr_checkouts.remove_as_of(&wt_path, at);
                }
                for (wt_path, tab, launch_override) in created_tabs {
                    core.reconcile_fan_out_tab(wt_path, tab, launch_override, cx);
                }
                if reconciled {
                    core.schedule_save(cx);
                    cx.notify();
                }
            });

            let result = outcome.result;
            let delivered = origin_handle
                .update(cx, |_, window, cx| {
                    origin_view
                        .update(cx, |this, cx| {
                            let same_dialog =
                                this.dialog.as_ref().is_some_and(|state| state.id == dialog_id);
                            match &result {
                                Ok(run) => {
                                    // Contestants on hosts are listed once their
                                    // hosts' git is asked again.
                                    let mut machines: Vec<&str> = run
                                        .contestants
                                        .iter()
                                        .filter_map(|c| {
                                            tempest_core::hosts::parse_host_path(&c.worktree_path)
                                                .map(|(machine, _)| machine)
                                        })
                                        .collect();
                                    machines.sort_unstable();
                                    machines.dedup();
                                    for machine in machines {
                                        this.sync_host_repos(machine, false, window, cx);
                                    }
                                    if same_dialog {
                                        this.dialog = None;
                                        this.open_fan_out_view(Some(run.id.clone()), window, cx);
                                    } else {
                                        this.notice.set(format!(
                                            "Started fan-out run '{}' ({} contestants).",
                                            run.name,
                                            run.contestants.len()
                                        ));
                                        cx.notify();
                                    }
                                }
                                Err(error) => {
                                    if same_dialog {
                                        this.fail_dialog(error.clone(), cx);
                                    } else {
                                        this.notice.set(error.clone());
                                        cx.notify();
                                    }
                                }
                            }
                        })
                        .is_ok()
                })
                .unwrap_or(false);
            if !delivered {
                let msg = match result {
                    Ok(run) => format!(
                        "Started fan-out run '{}' ({} contestants).",
                        run.name,
                        run.contestants.len()
                    ),
                    Err(error) => error,
                };
                core_entity.update(cx, |core, cx| core.show_notice(msg, cx));
            }
        })
        .detach();
    }

    // --- Compare Agent Runs overlay view ---

    pub(super) fn toggle_fan_out_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.fan_out_view.is_some() {
            self.close_fan_out_view(window, cx);
        } else {
            self.open_fan_out_view(None, window, cx);
        }
    }

    pub(super) fn open_fan_out_view(
        &mut self,
        select_run_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (manager, runs, live) = {
            let core = self.core.read(cx);
            (core.manager.clone(), core.fan_out_runs.clone(), core.collect_contestant_live())
        };
        let Some(manager) = manager else {
            return;
        };
        // Putting other window-covering overlays away first.
        self.set_pr_review_open(false, window, cx);
        self.set_pr_triage_open(false, window, cx);
        self.managing = None;
        self.scheduled_work = None;
        self.claude_cloud = None;
        self.change_reviews = None;
        self.architecture = None;

        if let Some(existing) = self.fan_out_view.clone() {
            if let Some(run_id) = select_run_id {
                existing.update(cx, |view, cx| view.select_run(&run_id, cx));
            }
            self.core.update(cx, |core, cx| core.reload_fan_out_runs(cx));
            cx.notify();
            return;
        }

        let host_client = self.core.read(cx).host.as_ref().map(|host| host.client().clone());
        let view = cx
            .new(|cx| FanOutView::new(runs, select_run_id.clone(), live, manager, host_client, cx));
        cx.subscribe_in(
            &view,
            window,
            |this, _, event: &FanOutViewEvent, window, cx| match event {
                FanOutViewEvent::StartNewRun => this.open_fan_out_dialog(None, window, cx),
                FanOutViewEvent::RefreshRuns => {
                    this.core.update(cx, |core, cx| core.reload_fan_out_runs(cx));
                }
                FanOutViewEvent::SelectedRunChanged => {
                    this.keep_generation = this.keep_generation.wrapping_add(1);
                }
                FanOutViewEvent::GoToAgent { worktree_path, agent_id, expected_identity } => {
                    this.open_verified_contestant_action(
                        worktree_path.clone(),
                        expected_identity.clone(),
                        ContestantAction::GoToAgent(agent_id.clone()),
                        window,
                        cx,
                    );
                }
                FanOutViewEvent::OpenDiff { worktree_path, expected_identity } => {
                    this.open_verified_contestant_action(
                        worktree_path.clone(),
                        expected_identity.clone(),
                        ContestantAction::OpenDiff,
                        window,
                        cx,
                    );
                }
                FanOutViewEvent::OpenPr { worktree_path, expected_identity } => {
                    this.open_verified_contestant_action(
                        worktree_path.clone(),
                        expected_identity.clone(),
                        ContestantAction::OpenPr,
                        window,
                        cx,
                    );
                }
                FanOutViewEvent::KeepContestant { run_id, worktree_path } => {
                    this.keep_contestant(run_id.clone(), worktree_path.clone(), window, cx);
                }
                FanOutViewEvent::RemoveRunRecord { run_id } => {
                    let run_id = run_id.clone();
                    this.core.update(cx, |core, cx| core.remove_fan_out_run_record(run_id, cx));
                }
                FanOutViewEvent::Close => this.close_fan_out_view(window, cx),
            },
        )
        .detach();
        self.fan_out_view = Some(view);
        self.focus.focus(window, cx);
        let win_id = self.window_id.clone();
        self.core.update(cx, |core, cx| {
            core.set_window_fan_out_open(&win_id, true);
            core.reload_fan_out_runs(cx);
        });
        cx.notify();
    }

    pub(super) fn close_fan_out_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.keep_generation = self.keep_generation.wrapping_add(1);
        if self.fan_out_view.take().is_some() {
            let win_id = self.window_id.clone();
            self.core.update(cx, |core, _| core.set_window_fan_out_open(&win_id, false));
            self.focus_current_tab(window, cx);
            cx.notify();
        }
    }

    /// Push live runs and attention state into [`FanOutView`] if open.
    pub(super) fn sync_fan_out_view(&mut self, cx: &mut Context<Self>) {
        let Some(view) = self.fan_out_view.clone() else {
            return;
        };
        let (runs, live) = {
            let core = self.core.read(cx);
            (core.fan_out_runs.clone(), core.collect_contestant_live())
        };
        view.update(cx, |view, cx| view.sync(&runs, live, cx));
    }

    // --- Contestant actions ---

    fn open_verified_contestant_action(
        &mut self,
        worktree_path: String,
        expected_identity: Option<WorktreeIdentity>,
        action: ContestantAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if tempest_core::hosts::is_host_path(&worktree_path) {
            if matches!(action, ContestantAction::OpenPr) {
                self.notice.set(
                    "Pull requests are not opened from worktrees on SSH hosts yet.".to_owned(),
                );
                cx.notify();
                return;
            }
            if self.core.read(cx).host_folders.find(&worktree_path).is_none() {
                self.notice.set(
                    "That contestant's worktree is not listed on its host (yet, or any more)."
                        .to_owned(),
                );
                cx.notify();
                return;
            }
            return self.perform_contestant_action(&worktree_path, action, window, cx);
        }
        let Some(expected) = expected_identity else {
            // Legacy record without recorded creation identity: allow read-only
            // viewing navigation if registered, but refuse PR creation on an
            // unverified path so a replacement worktree cannot be targeted.
            if matches!(action, ContestantAction::OpenPr) {
                self.notice.set(
                    "Cannot open a pull request from this legacy run record because its worktree identity was not recorded; open the worktree from the sidebar instead."
                        .to_owned(),
                );
                cx.notify();
                return;
            }
            if !self.core.read(cx).worktrees.values().flatten().any(|wt| wt.path == worktree_path) {
                self.notice.set("That contestant's worktree is no longer present.".to_owned());
                cx.notify();
                return;
            }
            return self.perform_contestant_action(&worktree_path, action, window, cx);
        };
        let path_bg = worktree_path.clone();
        cx.spawn_in(window, async move |this, cx| {
            let matches = cx
                .background_executor()
                .spawn(async move { expected.matches(Path::new(&path_bg)) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if !matches
                    || !this
                        .core
                        .read(cx)
                        .worktrees
                        .values()
                        .flatten()
                        .any(|wt| wt.path == worktree_path)
                {
                    this.notice.set(
                        "Contestant worktree is missing or was replaced by a different worktree."
                            .to_owned(),
                    );
                    if let Some(view) = this.fan_out_view.clone() {
                        view.update(cx, |v, cx| v.refresh(cx));
                    }
                    cx.notify();
                    return;
                }
                this.perform_contestant_action(&worktree_path, action, window, cx);
            });
        })
        .detach();
    }

    fn perform_contestant_action(
        &mut self,
        worktree_path: &str,
        action: ContestantAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            ContestantAction::GoToAgent(agent_id) => {
                self.go_to_contestant_agent(worktree_path, agent_id, window, cx);
            }
            ContestantAction::OpenDiff => {
                self.open_contestant_diff(worktree_path, window, cx);
            }
            ContestantAction::OpenPr => {
                self.open_contestant_pr(worktree_path, window, cx);
            }
        }
    }

    fn go_to_contestant_agent(
        &mut self,
        worktree_path: &str,
        agent_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Respect one-owner across windows: check who owns this specific agent
        // terminal first (whether another window or THIS detached window) before
        // falling back to the worktree's primary window.
        if let Some(id) = agent_id.as_deref() {
            let terminal_owner = self.core.read(cx).window_owning_terminal(id).map(|w| w.handle);
            if let Some(owner_handle) = terminal_owner {
                if owner_handle != self.window_handle {
                    let id = id.to_owned();
                    self.core.update(cx, |core, cx| core.route_focus_terminal(id, cx));
                    return;
                }
                if let Some((path, pane_id, tab_id)) =
                    self.current_tree(cx).and_then(|(p, tree)| {
                        let path = p.to_owned();
                        tree.all_panes().into_iter().find_map(|pane| {
                            let tab =
                                pane.tabs.iter().find(|t| t.terminal_id.as_deref() == Some(id))?;
                            Some((path.clone(), pane.id.clone(), tab.id.clone()))
                        })
                    })
                {
                    self.reveal_terminal_tab(&path, &pane_id, &tab_id, window, cx);
                    return;
                }
            }
        }
        let other_primary = self
            .core
            .read(cx)
            .primary_window_for_worktree(worktree_path)
            .filter(|w| w.handle != self.window_handle)
            .map(|w| (w.handle, w.view.clone()));
        if let Some((handle, view)) = other_primary {
            let wt = worktree_path.to_owned();
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, window, cx| {
                    window.activate_window();
                    let _ = view.update(cx, |app, cx| {
                        app.go_to_contestant_agent_local(&wt, agent_id, window, cx);
                    });
                });
            });
            return;
        }
        self.go_to_contestant_agent_local(worktree_path, agent_id, window, cx);
    }

    fn go_to_contestant_agent_local(
        &mut self,
        worktree_path: &str,
        agent_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_worktree(worktree_path, window, cx);
        self.vcs_mode.remove(worktree_path);
        // Find the contestant's agent tab (by recorded terminal/agent id, else first agent tab).
        let target_tab = self.core.read(cx).trees.get(worktree_path).and_then(|tree| {
            for pane in tree.all_panes() {
                if let Some(wanted) = agent_id.as_deref()
                    && let Some(tab) =
                        pane.tabs.iter().find(|tab| tab.terminal_id.as_deref() == Some(wanted))
                {
                    return Some((pane.id.clone(), tab.id.clone()));
                }
            }
            for pane in tree.all_panes() {
                if let Some(tab) = pane.tabs.iter().find(|tab| tab.kind.is_agent()) {
                    return Some((pane.id.clone(), tab.id.clone()));
                }
            }
            None
        });
        if let Some((pane_id, tab_id)) = target_tab {
            self.select_tab(&pane_id, &tab_id, window, cx);
        }
        cx.notify();
    }

    fn open_contestant_diff(
        &mut self,
        worktree_path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let other_primary = self
            .core
            .read(cx)
            .primary_window_for_worktree(worktree_path)
            .filter(|w| w.handle != self.window_handle)
            .map(|w| (w.handle, w.view.clone()));
        if let Some((handle, view)) = other_primary {
            let wt = worktree_path.to_owned();
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, window, cx| {
                    window.activate_window();
                    let _ = view.update(cx, |app, cx| {
                        app.select_worktree(&wt, window, cx);
                        app.show_vcs_since_trunk(&wt, window, cx);
                    });
                });
            });
            return;
        }
        self.select_worktree(worktree_path, window, cx);
        self.show_vcs_since_trunk(worktree_path, window, cx);
    }

    fn open_contestant_pr(
        &mut self,
        worktree_path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let other_primary = self
            .core
            .read(cx)
            .primary_window_for_worktree(worktree_path)
            .filter(|w| w.handle != self.window_handle)
            .map(|w| (w.handle, w.view.clone()));
        if let Some((handle, view)) = other_primary {
            let wt = worktree_path.to_owned();
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, window, cx| {
                    window.activate_window();
                    let _ = view.update(cx, |app, cx| {
                        app.select_worktree(&wt, window, cx);
                        app.open_or_update_pr(false, window, cx);
                    });
                });
            });
            return;
        }
        self.select_worktree(worktree_path, window, cx);
        self.open_or_update_pr(false, window, cx);
    }

    /// Keep `kept_worktree_path` and offer to delete the other contestants'
    /// worktrees one by one through the existing Archive/Delete confirmation
    /// dialog (never silently, never a busy agent's, never one with unsaved
    /// editors, never without a positive creation-identity match, and requiring
    /// explicit confirmation for any worktree with uncommitted changes).
    pub(super) fn keep_contestant(
        &mut self,
        run_id: String,
        kept_worktree_path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Snapshot live busy, unsaved-editor, identity & nested info before moving off-thread.
        struct SiblingSnapshot {
            worktree: Option<Worktree>,
            path: String,
            name: String,
            expected_identity: Option<WorktreeIdentity>,
            holds_nested: Vec<String>,
            agent_busy: bool,
            has_unsaved_editors: bool,
            /// On a host: the machine, the main checkout there, and the
            /// contestant's branch; none for one here.
            on_host: Option<(String, String, String)>,
        }
        let (manager, paths, kept_name, snapshots, client) = {
            let core = self.core.read(cx);
            if core.live && core.host.is_none() {
                self.notice.set(
                    "Cannot delete sibling worktrees from Keep without a connected terminal session (herdr-core); cannot verify whether agents are still running.".to_owned(),
                );
                cx.notify();
                return;
            }
            if core.keep_deleting_worktrees.contains(&kept_worktree_path) {
                self.notice
                    .set("Cannot keep this worktree: it is currently being deleted.".to_owned());
                cx.notify();
                return;
            }
            let Some(run) = core.fan_out_runs.iter().find(|r| r.id == run_id).cloned() else {
                return;
            };
            let Some(manager) = core.manager.clone() else {
                return;
            };
            let all_worktrees: Vec<Worktree> = core.worktrees.values().flatten().cloned().collect();
            let kept_name = run
                .contestants
                .iter()
                .find(|c| c.worktree_path == kept_worktree_path)
                .map(|c| c.worktree_name.clone())
                .unwrap_or_else(|| kept_worktree_path.clone());
            let snapshots: Vec<SiblingSnapshot> = run
                .contestants
                .iter()
                .map(|c| {
                    let wt = all_worktrees.iter().find(|w| w.path == c.worktree_path).cloned();
                    let nested: Vec<String> = all_worktrees
                        .iter()
                        .filter(|other| holds(&c.worktree_path, &other.path))
                        .map(|other| other.name.clone())
                        .collect();
                    let busy = core.is_worktree_agent_busy(&c.worktree_path);
                    let unsaved = core.has_unsaved_editors_in_worktree(&c.worktree_path, cx);
                    let on_host = tempest_core::hosts::parse_host_path(&c.worktree_path).map(
                        |(machine, _)| {
                            // Not another one that has something at its path now.
                            let repo = c.host_repo.clone().or_else(|| {
                                Some(core.host_folders.repo_of(&c.worktree_path)?.path.clone())
                            });
                            let repo = repo.unwrap_or_default();
                            (machine.to_owned(), repo, c.branch_name.clone())
                        },
                    );
                    SiblingSnapshot {
                        worktree: wt,
                        path: c.worktree_path.clone(),
                        name: c.worktree_name.clone(),
                        expected_identity: c.worktree_identity.clone(),
                        holds_nested: nested,
                        agent_busy: busy,
                        has_unsaved_editors: unsaved,
                        on_host,
                    }
                })
                .collect();
            let client = core.host.as_ref().map(|host| host.client().clone());
            (manager, core.paths.clone(), kept_name, snapshots, client)
        };
        self.keep_generation = self.keep_generation.wrapping_add(1);
        let generation = self.keep_generation;
        let (run_generation, run_gen_atom) =
            self.core.update(cx, |core, _| core.bump_keep_run_generation(&run_id));
        let view_id = self.fan_out_view.as_ref().map(|v| v.entity_id());

        let kept_name_bg = kept_name.clone();
        let run_id_bg = run_id.clone();
        let kept_path_bg = kept_worktree_path.clone();
        cx.spawn_in(window, async move |this, cx| {
            let prepared = cx
                .background_executor()
                .spawn(async move {
                    // Require a POSITIVE creation-identity match on the chosen winner
                    // (legacy records without `worktree_identity` remain viewable but
                    // cannot drive destructive Keep cleanup).
                    // A contestant on a host is the one made for the run when
                    // its host's git lists it at its path, on its branch.
                    // `Err` when the host could not tell.
                    let found_on_host = |snap: &SiblingSnapshot| -> Result<Option<String>, String> {
                        let (Some((machine, repo, branch)), Some((_, there))) =
                            (&snap.on_host, tempest_core::hosts::parse_host_path(&snap.path))
                        else {
                            return Ok(None);
                        };
                        let Some(client) = client.clone() else {
                            return Err("herdr-core is not running".to_owned());
                        };
                        let machine = machine.clone();
                        let runner = tempest_control::placement::HcRunner { client, machine };
                        if repo.is_empty() {
                            return Err("Tempest does not know its repository there".to_owned());
                        }
                        // By git's path, which is the one to delete.
                        match snap.path == kept_path_bg {
                            true => host_worktrees::kept_contestant_at(&runner, repo, branch, there),
                            false => host_worktrees::contestant_at(&runner, repo, branch, there),
                        }
                    };
                    let mut untold = None;
                    let winner_identity = snapshots
                        .iter()
                        .find(|s| s.path == kept_path_bg)
                        .and_then(|winner| {
                            if let Some((machine, repo, branch)) = winner.on_host.clone() {
                                let found = found_on_host(winner);
                                let found = found.map_err(|error| untold = Some(error)).ok()?;
                                return found.map(|there| WinnerIdentity::Host { machine, repo, branch, there });
                            }
                            let path = Path::new(&winner.path);
                            if winner.worktree.is_none() || !path.exists() {
                                return None;
                            }
                            let id = winner.expected_identity.as_ref()?;
                            id.matches(path).then(|| WinnerIdentity::Local(id.clone()))
                        });
                    if let Some(error) = untold {
                        return Err(format!("Cannot keep {kept_name_bg}: {error}. Try again."));
                    }
                    let Some(winner_identity) = winner_identity else {
                        return Err(format!(
                            "Cannot keep {kept_name_bg}: its worktree identity was not recorded, or the worktree is missing or was replaced."
                        ));
                    };

                    // Persist the Keep choice strictly; surface missing-run or I/O errors.
                    // Check the per-run atomic generation inside the lock so a superseded
                    // Keep task from another window can never overwrite a newer winner.
                    let mut marked = false;
                    let mut superseded = false;
                    let updated_store = FanOutStore::update_locked(&paths, |store| {
                        if run_gen_atom.load(std::sync::atomic::Ordering::Acquire) != run_generation
                        {
                            superseded = true;
                            return;
                        }
                        marked = store.mark_kept(&run_id_bg, &kept_path_bg);
                    })
                    .map_err(|err| format!("Could not record kept contestant: {err}"))?;
                    if superseded {
                        return Err(
                            "Stopped cleanup: another Keep operation superseded this one."
                                .to_owned(),
                        );
                    }
                    if !marked {
                        return Err("Run record no longer exists; cancelled cleanup.".to_owned());
                    }

                    let targets = manager.lock().sidebar_targets();
                    let mut inputs = Vec::with_capacity(snapshots.len());
                    let mut unrecorded_siblings: Vec<String> = Vec::new();
                    let mut wt_map: HashMap<String, (Worktree, WorktreeIdentity)> = HashMap::new();
                    let mut host_losers: HashMap<String, HostLoser> = HashMap::new();
                    for snap in snapshots {
                        if let Some((machine, repo, branch)) = snap.on_host.clone() {
                            let runner = client.as_ref().map(|client| {
                                tempest_control::placement::HcRunner {
                                    client: client.clone(),
                                    machine: machine.clone(),
                                }
                            });
                            // One that would be kept for the worktrees in it is not
                            // asked about.
                            let there = found_on_host(&snap).and_then(|there| {
                                let is_loser = snap.path != kept_path_bg;
                                if let (Some(at), Some(runner), true) = (&there, &runner, is_loser) {
                                    host_worktrees::check_holds_no_others(runner, &repo, at)?;
                                }
                                Ok(there)
                            });
                            if let Err(error) = &there
                                && snap.path != kept_path_bg
                            {
                                unrecorded_siblings.push(format!(
                                    "{} ({error}; delete it later if intended.)",
                                    snap.name
                                ));
                            }
                            let there = there.ok().flatten();
                            let found = there.is_some();
                            let there = there.unwrap_or_default();
                            // Looked up before checking uncommitted work and before asking,
                            // so a commit made during the checks or while the prompt is open
                            // keeps the branch.
                            let branch = if snap.path != kept_path_bg && found {
                                runner.as_ref().and_then(|runner| {
                                    host_worktrees::branch_target(runner, &repo, &branch)
                                        .ok()
                                        .flatten()
                                        .map(|at| BranchAt { name: branch.clone(), at })
                                })
                            } else {
                                None
                            };
                            let outer_uncommitted = if found {
                                runner.as_ref().and_then(|runner| {
                                    host_worktrees::uncommitted_count(runner, &there)
                                        .ok()
                                        .map(|count| count > 0)
                                })
                            } else {
                                Some(false)
                            };
                            let mut has_uncommitted = outer_uncommitted;
                            if snap.path != kept_path_bg && found {
                                let work = runner.as_ref().and_then(|runner| {
                                    host_worktrees::submodule_work(runner, &there).ok()
                                });
                                has_uncommitted =
                                    SubmoduleWork::uncommitted_with(work, outer_uncommitted);
                                let submodules = work.map(|it| it.commits);
                                host_losers.insert(
                                    snap.path.clone(),
                                    HostLoser {
                                        path: snap.path.clone(),
                                        name: snap.name.clone(),
                                        machine,
                                        repo,
                                        there,
                                        branch,
                                        has_uncommitted,
                                        submodules,
                                    },
                                );
                            }
                            inputs.push(ContestantCleanupInput {
                                worktree_path: snap.path,
                                worktree_name: snap.name,
                                exists: found,
                                identity_matches: found,
                                is_default: false,
                                holds_nested: Vec::new(),
                                agent_busy: snap.agent_busy,
                                has_unsaved_editors: snap.has_unsaved_editors,
                                has_uncommitted,
                            });
                            continue;
                        }
                        let path = Path::new(&snap.path);
                        let exists = snap.worktree.is_some() && path.exists();
                        let is_other = snap.path != kept_path_bg;
                        if is_other && exists && snap.expected_identity.is_none() {
                            unrecorded_siblings.push(format!(
                                "{} (Worktree identity was not recorded; delete manually if intended.)",
                                snap.name
                            ));
                        }
                        // Require POSITIVE identity match for destructive cleanup.
                        let identity_matches = exists
                            && snap.expected_identity.as_ref().is_some_and(|id| id.matches(path));
                        let is_default =
                            snap.worktree.as_ref().is_some_and(|w| w.name == "default");
                        let has_uncommitted = if exists && identity_matches {
                            targets
                                .iter()
                                .find(|t| t.worktree_path == snap.path)
                                .and_then(|t| t.has_uncommitted_changes().ok())
                        } else {
                            Some(false)
                        };
                        if let (Some(wt), Some(id)) = (snap.worktree, snap.expected_identity) {
                            wt_map.insert(snap.path.clone(), (wt, id));
                        }
                        inputs.push(ContestantCleanupInput {
                            worktree_path: snap.path,
                            worktree_name: snap.name,
                            exists,
                            identity_matches,
                            is_default,
                            holds_nested: snap.holds_nested,
                            agent_busy: snap.agent_busy,
                            has_unsaved_editors: snap.has_unsaved_editors,
                            has_uncommitted,
                        });
                    }
                    let plan = plan_keep_cleanup(&kept_path_bg, &inputs);
                    Ok((
                        updated_store.runs,
                        winner_identity,
                        plan,
                        wt_map,
                        unrecorded_siblings,
                        host_losers,
                    ))
                })
                .await;

            let _ = this.update_in(cx, |this, window, cx| {
                let (_updated_runs, winner_identity, plan, wt_map, unrecorded_siblings, host_losers) =
                    match prepared {
                        Ok(ok) => ok,
                        Err(msg) => {
                            this.notice.set(msg);
                            cx.notify();
                            return;
                        }
                    };
                // Check generation freshness BEFORE publishing, and merge ONLY
                // this run's kept designation into `core.fan_out_runs` so an
                // older snapshot from run A can never clobber run B's winner.
                if this.keep_generation != generation
                    || this.core.read(cx).keep_run_generation(&run_id) != run_generation
                {
                    cx.notify();
                    return;
                }
                let run_id_for_merge = run_id.clone();
                let winner_for_merge = kept_worktree_path.clone();
                this.core.update(cx, |core, cx| {
                    if let Some(run) =
                        core.fan_out_runs.iter_mut().find(|r| r.id == run_id_for_merge)
                    {
                        run.kept_worktree_path = Some(winner_for_merge);
                        cx.notify();
                    } else {
                        core.reload_fan_out_runs(cx);
                    }
                });
                if view_id.is_some() {
                    let same_view =
                        this.fan_out_view.as_ref().is_some_and(|v| {
                            v.entity_id() == view_id.unwrap()
                                && v.read(cx).selected_run_id() == Some(run_id.as_str())
                        });
                    if !same_view {
                        cx.notify();
                        return;
                    }
                }
                let mut blocked_messages: Vec<String> = plan
                    .blocked()
                    .into_iter()
                    .map(|(item, reason)| format!("{} ({reason})", item.worktree_name))
                    .collect();
                blocked_messages.extend(unrecorded_siblings);

                let mut queue: Vec<KeepDeleteCandidate> = Vec::new();
                let mut host_queue: Vec<HostLoser> = Vec::new();
                {
                    let core = this.core.read(cx);
                    for item in plan.eligible() {
                        if core.is_worktree_agent_busy(&item.worktree_path) {
                            blocked_messages.push(format!(
                                "{} (Agent is still running or busy. Wait for it to finish or stop it first.)",
                                item.worktree_name
                            ));
                            continue;
                        }
                        if core.has_unsaved_editors_in_worktree(&item.worktree_path, cx) {
                            blocked_messages.push(format!(
                                "{} (Worktree has unsaved editor changes. Save or close them first.)",
                                item.worktree_name
                            ));
                            continue;
                        }
                        if !matches!(item.disposition, CleanupDisposition::Eligible { .. }) {
                            continue;
                        }
                        if let Some(loser) = host_losers.get(&item.worktree_path) {
                            host_queue.push(loser.clone());
                        } else if let Some((worktree, expected_identity)) =
                            wt_map.get(&item.worktree_path).cloned()
                        {
                            queue.push(KeepDeleteCandidate { worktree, expected_identity });
                        }
                    }
                }

                if !blocked_messages.is_empty() {
                    this.notice.set(format!("Kept {kept_name}. Skipped: {}", blocked_messages.join("; ")));
                } else if queue.is_empty() && host_queue.is_empty() {
                    this.notice.set(format!(
                        "Kept {kept_name}. No other contestant worktrees remain to delete."
                    ));
                }

                let keep_ctx = KeepContext {
                    run_id,
                    winner_path: kept_worktree_path,
                    winner_name: kept_name,
                    winner_identity,
                    generation,
                    run_generation,
                };
                if !host_queue.is_empty() {
                    // Those on hosts first, asked about together; then
                    // those here, one by one.
                    this.delete_host_losers(host_queue, keep_ctx, queue, window, cx);
                } else if !queue.is_empty() && this.dialog.is_none() {
                    this.advance_keep_queue(keep_ctx, queue, window, cx);
                } else {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Ask once whether to delete the losing contestants on hosts, delete
    /// them there (with their branches if asked), then go on to those here.
    pub(super) fn delete_host_losers(
        &mut self,
        losers: Vec<HostLoser>,
        keep_ctx: KeepContext,
        queue: Vec<KeepDeleteCandidate>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(host) = self.core.read(cx).host.clone() else {
            return;
        };
        let detail = host_losers_question(&keep_ctx.winner_name, &losers);
        let has_branches = losers.iter().any(|loser| loser.branch.is_some());
        let answers: &[&str] = match has_branches {
            true => &["Delete with Branches", "Delete Worktrees", "Keep Them"],
            false => &["Delete Worktrees", "Keep Them"],
        };
        let answer = window.prompt(
            gpui_kit::PromptLevel::Warning,
            &format!(
                "Delete {} contestant {} on SSH hosts?",
                losers.len(),
                if losers.len() == 1 { "worktree" } else { "worktrees" }
            ),
            Some(&detail),
            answers,
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let Ok(answer) = answer.await else {
                return;
            };
            let with_branches = match (answer, has_branches) {
                (0, true) => true,
                (1, true) | (0, false) => false,
                _ => {
                    let _ = this.update_in(cx, |this, window, cx| {
                        if !queue.is_empty() && this.dialog.is_none() {
                            this.advance_keep_queue(keep_ctx, queue, window, cx);
                        }
                    });
                    return;
                }
            };
            // Not once the one that is kept is gone, which can be since they were asked.
            let (checked, client) = (keep_ctx.clone(), host.client().clone());
            let checked = cx
                .background_executor()
                .spawn(async move { checked.check_winner(Some(&client)) })
                .await;
            if let Err(error) = checked {
                let _ = this.update_in(cx, |this, _, cx| {
                    this.notice.set(error);
                    cx.notify();
                });
                return;
            }
            enum PreRemoval {
                WinnerFailed(String),
                Checked { check: Result<(), String>, terminals: Result<Vec<HcTerminal>, String> },
            }
            enum GateDecision {
                Proceed,
                Skip(&'static str),
                KeepWithError(String),
            }
            enum HostLoserOutcome {
                Skipped(&'static str),
                Tried {
                    removed: Result<Option<String>, String>,
                    listed: Result<tempest_core::hosts::HostListing, String>,
                    is_gone: bool,
                },
            }
            let mut folders = HashMap::new();
            let mut results = Vec::new();
            for loser in losers {
                // Skip immediately if the app already sees a busy agent or
                // unsaved editor before touching the host.
                let pre_skip = this.read_with(cx, |this, cx| {
                    this.core.read(cx).host_loser_skip_reason(&loser, None, cx)
                });
                match pre_skip {
                    Ok(Some(reason)) => {
                        results.push((loser, HostLoserOutcome::Skipped(reason)));
                        continue;
                    }
                    Ok(None) => {}
                    Err(_) => return,
                }
                let runner = tempest_control::placement::HcRunner {
                    client: host.client().clone(),
                    machine: loser.machine.clone(),
                };
                let runner = Arc::new(runner);
                let removal = HostRemoval::agreed(loser.has_uncommitted, loser.submodules);
                // Again for each: the ones before can take a while. Its tabs stay open
                // if it would be kept.
                let (looked_at, checked, there, host_check) =
                    (loser.clone(), keep_ctx.clone(), runner.clone(), host.clone());
                let pre = cx
                    .background_executor()
                    .spawn(async move {
                        if let Err(error) = checked.check_winner(Some(&there.client)) {
                            return PreRemoval::WinnerFailed(error);
                        }
                        let HostLoser { repo, there: at, machine, .. } = &looked_at;
                        let check = host_worktrees::check_removal(&*there, repo, at, removal);
                        // Last, so that it is as fresh as can be.
                        let terminals = host_check.hosted_on(Some(machine)).map_err(|error| {
                            format!(
                                "whether an agent is running could not be told ({})",
                                tempest_core::redact::without_secrets_in_plain_output(
                                    &error.to_string()
                                )
                                .trim()
                            )
                        });
                        PreRemoval::Checked { check, terminals }
                    })
                    .await;
                // Its tabs first, which ends what runs in them — but only after
                // checking again that no agent or unsaved editor appeared meanwhile.
                let removable = match pre {
                    PreRemoval::WinnerFailed(error) => Err(error),
                    PreRemoval::Checked { check, terminals } => {
                        let decision = this.update_in(cx, |this, window, cx| {
                            if let Some(reason) = this.core.read(cx).host_loser_skip_reason(
                                &loser,
                                terminals.as_deref().ok(),
                                cx,
                            ) {
                                return GateDecision::Skip(reason);
                            }
                            match check.and_then(|()| terminals.map(|_| ())) {
                                Ok(()) => {
                                    let folder =
                                        this.core.read(cx).host_folders.find(&loser.path).cloned();
                                    folders
                                        .extend(folder.map(|folder| (loser.path.clone(), folder)));
                                    this.forget_host_folder(&loser.path, window, cx);
                                    GateDecision::Proceed
                                }
                                Err(error) => GateDecision::KeepWithError(error),
                            }
                        });
                        match decision {
                            Ok(GateDecision::Proceed) => Ok(()),
                            Ok(GateDecision::Skip(reason)) => {
                                results.push((loser, HostLoserOutcome::Skipped(reason)));
                                continue;
                            }
                            Ok(GateDecision::KeepWithError(error)) => Err(error),
                            Err(_) => return,
                        }
                    }
                };
                let result = cx.background_executor().spawn(async move {
                    let HostLoser { repo, there, branch, .. } = &loser;
                    let removed = removable.and_then(|()| {
                        let delete_branch = with_branches.then_some(branch.as_ref()).flatten();
                        let branch_missing = with_branches && branch.is_none();
                        host_worktrees::remove_worktree(
                            &*runner,
                            repo,
                            there,
                            removal,
                            delete_branch,
                        )
                        .map(|branch_error| {
                            branch_error.or_else(|| {
                                branch_missing.then(|| {
                                    "its commit could not be checked before deletion".to_owned()
                                })
                            })
                        })
                    });
                    let listed = host_worktrees::list_worktrees(&*runner, repo);
                    // Its repository can be gone too, and then lists nothing.
                    let is_gone = removed.is_err()
                        && listed.is_err()
                        && host_worktrees::is_gone_with_repo(&*runner, repo, there);
                    (loser, HostLoserOutcome::Tried { removed, listed, is_gone })
                });
                results.push(result.await);
            }
            let _ = this.update_in(cx, |this, window, cx| {
                let mut problems = Vec::new();
                for (loser, outcome) in results {
                    let (removed, listed, is_gone) = match outcome {
                        HostLoserOutcome::Skipped(reason) => {
                            problems.push(format!(
                                "Skipped {} on {}: {reason}",
                                loser.name, loser.machine
                            ));
                            continue;
                        }
                        HostLoserOutcome::Tried { removed, listed, is_gone } => {
                            (removed, listed, is_gone)
                        }
                    };
                    let deleted = removed.is_ok().then(|| loser.path.clone());
                    match removed {
                        Ok(None) => {}
                        Ok(Some(branch_error)) => problems.push(format!(
                            "{} was deleted, but its branch was not: {branch_error}",
                            loser.name
                        )),
                        Err(error) => {
                            problems.push(format!(
                                "{} could not be deleted on {}: {error}",
                                loser.name, loser.machine
                            ));
                            // By the path the run has it by, not git's.
                            let folder = folders.remove(&loser.path);
                            this.core.update(cx, |core, cx| match folder {
                                _ if is_gone => {
                                    core.forget_host_issues(std::slice::from_ref(&loser.path), cx)
                                }
                                Some(folder) => {
                                    let _ = core.host_folders.put_back(folder, &loser.there);
                                }
                                None => {}
                            });
                        }
                    }
                    if let Ok(listed) = listed {
                        this.apply_listed_worktrees(
                            &loser.machine,
                            &loser.repo,
                            &listed,
                            deleted.as_slice(),
                            window,
                            cx,
                        );
                    }
                }
                this.host_folders_changed(cx);
                if !problems.is_empty() {
                    this.notice.set(problems.join("\n"));
                }
                if !queue.is_empty() && this.dialog.is_none() {
                    this.advance_keep_queue(keep_ctx, queue, window, cx);
                } else {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Re-sample the winner and the next eligible sibling worktree off-thread
    /// and open its Archive/Delete confirmation dialog, stopping if the winner
    /// vanished or the run changed, and skipping any sibling that vanished, was
    /// replaced on disk, became busy, or gained unsaved editors.
    pub(super) fn advance_keep_queue(
        &mut self,
        keep_ctx: KeepContext,
        mut queue: Vec<KeepDeleteCandidate>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.keep_generation != keep_ctx.generation
            || self.core.read(cx).keep_run_generation(&keep_ctx.run_id) != keep_ctx.run_generation
        {
            return;
        }
        let Some(manager) = self.core.read(cx).manager.clone() else {
            return;
        };
        let view_id = self.fan_out_view.as_ref().map(|v| v.entity_id());

        while !queue.is_empty() {
            let next = queue.remove(0);
            let skip_reason: Option<Option<String>> = {
                let core = self.core.read(cx);
                let still_present =
                    core.worktrees.values().flatten().any(|wt| wt.path == next.worktree.path);
                if !still_present {
                    Some(None)
                } else if core.is_worktree_agent_busy(&next.worktree.path) {
                    Some(Some(format!(
                        "Skipped {}: its agent is running or busy.",
                        next.worktree.name
                    )))
                } else if core.has_unsaved_editors_in_worktree(&next.worktree.path, cx) {
                    Some(Some(format!(
                        "Skipped {}: it has unsaved editor changes.",
                        next.worktree.name
                    )))
                } else if core
                    .worktrees
                    .values()
                    .flatten()
                    .any(|other| holds(&next.worktree.path, &other.path))
                {
                    Some(Some(format!("Skipped {}: it holds other worktrees.", next.worktree.name)))
                } else {
                    None
                }
            };
            if let Some(notice) = skip_reason {
                if let Some(msg) = notice {
                    self.notice.set(msg);
                }
                continue;
            }

            let next_path = next.worktree.path.clone();
            let expected_identity = next.expected_identity.clone();
            let checked = keep_ctx.clone();
            let client = self.core.read(cx).host.as_ref().map(|host| host.client().clone());
            cx.spawn_in(window, async move |this, cx| {
                let (winner_ok, still_matches, has_uncommitted, submodules) = cx
                    .background_executor()
                    .spawn(async move {
                        let winner_ok = checked.check_winner(client.as_ref());
                        if winner_ok.is_err() {
                            return (winner_ok, false, Some(false), Some(false));
                        }
                        let path = Path::new(&next_path);
                        let matches = path.exists() && expected_identity.matches(path);
                        if !matches {
                            return (Ok(()), false, Some(false), Some(false));
                        }
                        let targets = manager.lock().sidebar_targets();
                        let target = targets.iter().find(|t| t.worktree_path == next_path);
                        let outer = target.and_then(|t| t.has_uncommitted_changes().ok());
                        let work = target.and_then(|t| t.submodule_work().ok());
                        let dirty = SubmoduleWork::uncommitted_with(work, outer);
                        let submodules = work.map(|it| it.commits);
                        (Ok(()), true, dirty, submodules)
                    })
                    .await;

                let _ = this.update_in(cx, |this, window, cx| {
                    if this.keep_generation != keep_ctx.generation
                        || this.core.read(cx).keep_run_generation(&keep_ctx.run_id)
                            != keep_ctx.run_generation
                    {
                        return;
                    }
                    if view_id.is_some() {
                        let same_view = this.fan_out_view.as_ref().is_some_and(|v| {
                            v.entity_id() == view_id.unwrap()
                                && v.read(cx).selected_run_id() == Some(keep_ctx.run_id.as_str())
                        });
                        if !same_view {
                            return;
                        }
                    }
                    if this.dialog.is_some() {
                        return;
                    }
                    let (winner_present, present, busy, unsaved) = {
                        let core = this.core.read(cx);
                        (
                            keep_ctx.winner_is_listed(core),
                            core.worktrees
                                .values()
                                .flatten()
                                .any(|wt| wt.path == next.worktree.path),
                            core.is_worktree_agent_busy(&next.worktree.path),
                            core.has_unsaved_editors_in_worktree(&next.worktree.path, cx),
                        )
                    };
                    let winner_ok = winner_ok.and_then(|()| match winner_present {
                        true => Ok(()),
                        false => Err(format!(
                            "Stopped cleanup: kept worktree {} is missing or was replaced.",
                            keep_ctx.winner_name
                        )),
                    });
                    if let Err(error) = winner_ok {
                        this.notice.set(error);
                        cx.notify();
                        return;
                    }
                    if !present || !still_matches {
                        this.notice.set(format!(
                            "Skipped {}: its worktree is missing or was replaced.",
                            next.worktree.name
                        ));
                        this.advance_keep_queue(keep_ctx, queue, window, cx);
                        return;
                    }
                    if busy {
                        this.notice.set(format!(
                            "Skipped {}: its agent is running or busy.",
                            next.worktree.name
                        ));
                        this.advance_keep_queue(keep_ctx, queue, window, cx);
                        return;
                    }
                    if unsaved {
                        this.notice.set(format!(
                            "Skipped {}: it has unsaved editor changes.",
                            next.worktree.name
                        ));
                        this.advance_keep_queue(keep_ctx, queue, window, cx);
                        return;
                    }
                    this.open_delete_worktree_for_keep(
                        next.worktree,
                        keep_dirty_warning(has_uncommitted, submodules),
                        has_uncommitted,
                        submodules,
                        next.expected_identity,
                        keep_ctx,
                        queue,
                        window,
                        cx,
                    );
                });
            })
            .detach();
            return;
        }
        cx.notify();
    }

    /// Minimal sidebar badge for a worktree belonging to a fan-out run.
    /// Kept as a single self-contained helper so `app_view.rs`'s sidebar row
    /// diff stays minimal alongside PR #39.
    pub(super) fn render_sidebar_run_badge(
        &self,
        worktree_path: &str,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (run_id, label) = {
            let core = self.core.read(cx);
            let run = core
                .fan_out_runs
                .iter()
                .find(|r| r.contestants.iter().any(|c| c.worktree_path == worktree_path))?;
            (run.id.clone(), format!("run: {}", run.name))
        };
        Some(
            div()
                .id(SharedString::from(format!("sidebar-run-badge-{}", worktree_path)))
                .mt_0p5()
                .h(px(16.))
                .px_1p5()
                .rounded_sm()
                .bg(theme::blue().opacity(0.14))
                .text_size(px(10.))
                .text_color(theme::blue())
                .flex()
                .items_center()
                .gap_1()
                .self_start()
                .max_w_full()
                .cursor_pointer()
                .hover(|s| s.bg(theme::blue().opacity(0.24)))
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.open_fan_out_view(Some(run_id.clone()), window, cx);
                }))
                .child(Icon::new(IconName::Columns2).with_size(px(9.)))
                .child(div().truncate().child(label))
                .into_any_element(),
        )
    }
}

#[cfg(test)]
impl AppCore {
    /// Record a run, given as JSON, on disk and in the app.
    pub(super) fn record_run(&mut self, run: serde_json::Value) {
        let mut run: FanOutRun = serde_json::from_value(run).unwrap();
        for contestant in &mut run.contestants {
            // Of those on this Mac.
            contestant.worktree_identity =
                WorktreeIdentity::capture(Path::new(&contestant.worktree_path));
        }
        FanOutStore::append_run(&self.paths, run.clone()).unwrap();
        self.fan_out_runs = vec![run];
    }

    /// The worktree that was kept of a run on disk.
    pub(super) fn kept_of_run(&self, id: &str) -> Option<String> {
        FanOutStore::load(&self.paths).find(id)?.kept_worktree_path.clone()
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use gpui_kit::{Focusable as _, TestAppContext};
    use tempest_core::fan_out::{FanOutStore, MAX_CONTESTANTS, MIN_CONTESTANTS};
    use tempest_core::types::AgentKind;

    use super::super::agents::Hosted;
    use super::super::dialogs::{ArchiveBranchState, Dialog, DialogState};
    use super::super::test_support::{app_on_repo, eventually};
    use crate::fan_out_view::ContestantStatus;

    fn git_head(dir: &str) -> String {
        let out = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    #[gpui_kit::test]
    fn fan_out_dialog_defaults_enforces_caps_and_starts_run(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let worktrees_root = scratch.config.join("wt-root");
        // Point worktreeRoot inside the scratch directory and set a prepare script.
        let repo_path = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].path.clone());
        let manager = view.read_with(cx, |app, cx| app.core.read(cx).manager.clone().unwrap());
        {
            let mut mgr = manager.lock();
            let mut cfg = mgr.config().clone();
            cfg.worktree_root = worktrees_root.to_string_lossy().into_owned();
            cfg.max_concurrent_agents = Some(4);
            mgr.save_config(cfg).unwrap();
            let mut settings = mgr.repo_settings(&repo_path);
            settings.prepare_script = "echo ok > .prepared".to_owned();
            mgr.save_repo_settings(&repo_path, &settings).unwrap();
        }
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.worktree_root = worktrees_root.to_string_lossy().into_owned();
                core.config.max_concurrent_agents = Some(4);
            });
        });

        // Open dialog via command palette command.
        view.update_in(cx, |app, window, cx| app.run_command("fan-out.start", window, cx));
        view.read_with(cx, |app, _| {
            let Some(DialogState { dialog: Dialog::FanOut { contestants, .. }, .. }) = &app.dialog
            else {
                panic!("expected Dialog::FanOut");
            };
            assert_eq!(contestants.len(), MIN_CONTESTANTS, "defaults to 2 contestants");
        });

        // Cannot remove below 2; can add up to 5; 6th is refused.
        view.update(cx, |app, cx| app.fan_out_remove_contestant(0, cx));
        view.read_with(cx, |app, _| {
            let Some(DialogState { dialog: Dialog::FanOut { contestants, .. }, .. }) = &app.dialog
            else {
                unreachable!()
            };
            assert_eq!(contestants.len(), MIN_CONTESTANTS);
        });
        for _ in 0..5 {
            view.update_in(cx, |app, window, cx| app.fan_out_add_contestant(window, cx));
        }
        view.read_with(cx, |app, _| {
            let Some(DialogState { dialog: Dialog::FanOut { contestants, .. }, .. }) = &app.dialog
            else {
                unreachable!()
            };
            assert_eq!(contestants.len(), MAX_CONTESTANTS, "capped at 5 contestants");
        });

        // Empty prompt fails validation.
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        view.read_with(cx, |app, _| {
            let err = app.dialog.as_ref().and_then(|s| s.error.clone()).unwrap_or_default();
            assert!(err.contains("Prompt"), "unexpected error: {err}");
        });

        // 5 contestants exceeds global cap of 4.
        view.update_in(cx, |app, window, cx| {
            if let Some(DialogState { dialog: Dialog::FanOut { prompt, .. }, .. }) = &app.dialog {
                prompt.update(cx, |p, cx| p.set_value("Compare implementations", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        view.read_with(cx, |app, _| {
            let err = app.dialog.as_ref().and_then(|s| s.error.clone()).unwrap_or_default();
            assert!(err.contains("global limit"), "expected cap error, got: {err}");
        });

        // Trim back to 2 contestants (both Claude with different models) and submit.
        for _ in 0..3 {
            view.update(cx, |app, cx| app.fan_out_remove_contestant(2, cx));
        }
        view.update_in(cx, |app, window, cx| {
            if let Some(DialogState { dialog: Dialog::FanOut { name, contestants, .. }, .. }) =
                &mut app.dialog
            {
                name.update(cx, |n, cx| n.set_value("refactor-auth", window, cx));
                contestants[0].agent = AgentKind::Claude;
                contestants[0].model.update(cx, |m, cx| m.set_value("opus", window, cx));
                contestants[0].effort.update(cx, |e, cx| e.set_value("high", window, cx));
                contestants[1].agent = AgentKind::Claude;
                contestants[1].model.update(cx, |m, cx| m.set_value("sonnet", window, cx));
            }
            app.submit_dialog(window, cx);
        });

        eventually(cx, "fan-out run completes and opens Compare view", |cx| {
            view.read_with(cx, |app, _| app.dialog.is_none() && app.fan_out_view.is_some())
        });

        let main_sha = git_head(&scratch.worktree);
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert_eq!(core.fan_out_runs.len(), 1);
            let run = &core.fan_out_runs[0];
            assert_eq!(run.name, "refactor-auth");
            assert_eq!(run.base_commit, main_sha);
            assert_eq!(run.contestants.len(), 2);
            for c in &run.contestants {
                assert!(Path::new(&c.worktree_path).is_dir());
                assert!(Path::new(&c.worktree_path).join(".prepared").is_file());
                assert_eq!(git_head(&c.worktree_path), main_sha);
                assert!(core.trees.contains_key(&c.worktree_path));
            }
            let fv = app.fan_out_view.as_ref().unwrap().read(cx);
            assert_eq!(fv.run_count(), 1);
            assert_eq!(fv.selected_run_id(), Some(run.id.as_str()));
        });

        // Persisted on disk in fan-out-runs.json.
        let reloaded = FanOutStore::load(&tempest_core::config::Paths::new(&scratch.config));
        assert_eq!(reloaded.runs.len(), 1);
    }

    /// herdr-core starts the first contestant's agent, but its answer makes no
    /// sense, and the second worktree cannot be made. The dialog tells of both.
    #[gpui_kit::test]
    fn a_fan_out_that_ends_early_tells_of_an_agent_that_may_be_running(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt as _;
        use tempest_hc::{HcClient, ScratchCore, Spoilt, find_hc_for_test, labels};
        use tempest_term::hosted::SessionHost;

        let Some(hc) = find_hc_for_test() else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let state = tempfile::Builder::new().prefix("fo").tempdir_in("/tmp").unwrap();
        let session = format!("fan-out-unsure-{}", std::process::id());
        let hosted = ScratchCore::start(&hc, &session, state.path()).unwrap();
        let spoiling = hosted.spoiling_launch_answers(Spoilt::Unreadable);
        let client = HcClient::connect_socket(&spoiling).unwrap();

        let (scratch, view, cx) = app_on_repo(cx);
        let agent = scratch.config.join("stand-in-agent");
        std::fs::write(&agent, "#!/bin/sh\nsleep 600\n").unwrap();
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let agent = agent.to_string_lossy().into_owned();
        let worktrees_root = scratch.config.join("wt-root");
        let slug = tempest_core::worktree::repo_slug(&scratch.worktree);
        std::fs::create_dir_all(worktrees_root.join(slug).join("cut-codex/taken")).unwrap();
        let manager = view.read_with(cx, |app, cx| app.core.read(cx).manager.clone().unwrap());
        {
            let mut mgr = manager.lock();
            let mut cfg = mgr.config().clone();
            cfg.worktree_root = worktrees_root.to_string_lossy().into_owned();
            cfg.claude_path = Some(agent.clone());
            cfg.codex_path = Some(agent);
            mgr.save_config(cfg).unwrap();
        }
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| core.host = Some(SessionHost::from_client(client)));
            app.run_command("fan-out.start", window, cx);
            let Some(DialogState {
                dialog: Dialog::FanOut { prompt, name, contestants, .. }, ..
            }) = &app.dialog
            else {
                panic!("expected Dialog::FanOut");
            };
            assert_eq!(contestants[0].agent, AgentKind::Claude);
            assert_eq!(contestants[1].agent, AgentKind::Codex);
            prompt.update(cx, |p, cx| p.set_value("go", window, cx));
            name.update(cx, |n, cx| n.set_value("cut", window, cx));
            app.submit_dialog(window, cx);
        });
        let mut error = String::new();
        eventually(cx, "the dialog says why the run ended", |cx| {
            error = view.read_with(cx, |app, _| {
                app.dialog.as_ref().and_then(|state| state.error.clone()).unwrap_or_default()
            });
            !error.is_empty()
        });

        let told = error.split_once("\ncut-claude: ");
        let (why, unsure) = told.unwrap_or_else(|| panic!("no word of the first: {error}"));
        assert!(why.contains("cut-codex"), "{error}");
        let running = hosted.connect().unwrap().list(&Default::default()).unwrap();
        assert_eq!(running.len(), 1);
        let id = &running[0].labels[labels::TERMINAL];
        assert!(unsure.contains(&format!("look for {id} ")), "{error}");
        // The run has it too.
        view.read_with(cx, |app, cx| {
            let run = &app.core.read(cx).fan_out_runs[0];
            assert_eq!(run.contestants.len(), 1);
            assert_eq!(run.contestants[0].launch_error.as_deref(), Some(unsure));
        });
    }

    #[gpui_kit::test]
    fn fan_out_compare_view_shows_status_diffs_and_navigates(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let worktrees_root = scratch.config.join("wt-root");
        let manager = view.read_with(cx, |app, cx| app.core.read(cx).manager.clone().unwrap());
        {
            let mut mgr = manager.lock();
            let mut cfg = mgr.config().clone();
            cfg.worktree_root = worktrees_root.to_string_lossy().into_owned();
            mgr.save_config(cfg).unwrap();
        }
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.worktree_root = worktrees_root.to_string_lossy().into_owned();
            });
        });

        // Start a 2-contestant run.
        view.update_in(cx, |app, window, cx| {
            app.run_command("fan-out.start", window, cx);
            if let Some(DialogState { dialog: Dialog::FanOut { prompt, name, .. }, .. }) =
                &app.dialog
            {
                prompt.update(cx, |p, cx| p.set_value("Update notes", window, cx));
                name.update(cx, |n, cx| n.set_value("notes-run", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "compare view opened", |cx| {
            view.read_with(cx, |app, cx| {
                app.fan_out_view.is_some() && !app.core.read(cx).fan_out_runs.is_empty()
            })
        });

        let (wt0, wt1, agent0, agent1) = view.read_with(cx, |app, cx| {
            let run = &app.core.read(cx).fan_out_runs[0];
            (
                run.contestants[0].worktree_path.clone(),
                run.contestants[1].worktree_path.clone(),
                run.contestants[0].agent_id.clone().unwrap(),
                run.contestants[1].agent_id.clone().unwrap(),
            )
        });

        // Edit notes.txt in wt0 so diff stats against base are non-zero.
        std::fs::write(Path::new(&wt0).join("notes.txt"), "one\ntwo\nthree\nfour\n").unwrap();

        // Simulate live hosted states: contestant 0 Working, contestant 1 Done (turn 1 unseen).
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.hosted.insert(
                    agent0.clone(),
                    Hosted {
                        address: "t1".into(),
                        worktree: wt0.clone(),
                        kind: "claude".into(),
                        state: Some("working".into()),
                        labelled_at: 0,
                        turn: 0,
                        seen_turn: 0,
                        session: None,
                        instance: None,
                        created_ms: 0,
                        pid: None,
                        notify_on_complete: true,
                    },
                );
                core.hosted.insert(
                    agent1.clone(),
                    Hosted {
                        address: "t2".into(),
                        worktree: wt1.clone(),
                        kind: "codex".into(),
                        state: Some("idle".into()),
                        labelled_at: 0,
                        turn: 1,
                        seen_turn: 0,
                        session: None,
                        instance: None,
                        created_ms: 0,
                        pid: None,
                        notify_on_complete: true,
                    },
                );
                cx.notify();
            });
            if let Some(fv) = app.fan_out_view.clone() {
                fv.update(cx, |v, cx| v.refresh(cx));
            }
            cx.notify();
        });

        eventually(cx, "diff stats loaded for contestants", |cx| {
            view.read_with(cx, |app, cx| {
                let fv = app.fan_out_view.as_ref().unwrap().read(cx);
                fv.metrics_loaded_count() == 2 && fv.stats_for(&wt0).is_some()
            })
        });

        view.read_with(cx, |app, cx| {
            let fv = app.fan_out_view.as_ref().unwrap().read(cx);
            let stats = fv.stats_for(&wt0).unwrap();
            assert_eq!(stats.additions, 2);
            assert_eq!(stats.files_changed, 1);
            assert_eq!(fv.live_status_for(&wt0).unwrap().status, ContestantStatus::Working);
            assert_eq!(fv.live_status_for(&wt1).unwrap().status, ContestantStatus::Done);
        });

        // Cmd+W closes the Compare view without closing tabs behind it.
        view.update_in(cx, |app, window, cx| app.run_command("close-tab", window, cx));
        assert!(view.read_with(cx, |app, _| app.fan_out_view.is_none()));

        // Open Diff navigates to contestant 0's Git view in SinceTrunk scope.
        view.update_in(cx, |app, window, cx| {
            app.open_fan_out_view(None, window, cx);
            app.open_contestant_diff(&wt0, window, cx);
        });
        view.read_with(cx, |app, _| {
            assert!(app.fan_out_view.is_none());
            assert_eq!(app.selected.as_deref(), Some(wt0.as_str()));
            assert!(app.vcs_mode.contains(&wt0));
        });

        // Go to Agent exits VCS mode and focuses contestant 1's agent tab.
        view.update_in(cx, |app, window, cx| {
            app.open_fan_out_view(None, window, cx);
            app.go_to_contestant_agent(&wt1, Some(agent1.clone()), window, cx);
        });
        view.read_with(cx, |app, cx| {
            assert!(app.fan_out_view.is_none());
            assert_eq!(app.selected.as_deref(), Some(wt1.as_str()));
            assert!(!app.vcs_mode.contains(&wt1));
            let selected_tab = app.current_pane(cx).and_then(|p| p.selected_tab());
            assert_eq!(selected_tab.and_then(|t| t.terminal_id.as_deref()), Some(agent1.as_str()));
        });

        // Open PR opens the existing OpenPr dialog on the contestant's worktree.
        view.update_in(cx, |app, window, cx| {
            app.open_fan_out_view(None, window, cx);
            app.open_contestant_pr(&wt1, window, cx);
        });
        view.read_with(cx, |app, _| {
            assert!(matches!(
                &app.dialog,
                Some(DialogState { dialog: Dialog::OpenPr { worktree, .. }, .. })
                if worktree.path == wt1
            ));
        });
    }

    #[gpui_kit::test]
    fn fan_out_keep_this_one_protects_busy_and_requires_dirty_confirmation(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let worktrees_root = scratch.config.join("wt-root");
        let manager = view.read_with(cx, |app, cx| app.core.read(cx).manager.clone().unwrap());
        {
            let mut mgr = manager.lock();
            let mut cfg = mgr.config().clone();
            cfg.worktree_root = worktrees_root.to_string_lossy().into_owned();
            mgr.save_config(cfg).unwrap();
        }
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.worktree_root = worktrees_root.to_string_lossy().into_owned();
            });
        });

        // Create a 3-contestant run.
        view.update_in(cx, |app, window, cx| {
            app.run_command("fan-out.start", window, cx);
            app.fan_out_add_contestant(window, cx);
            if let Some(DialogState { dialog: Dialog::FanOut { prompt, name, .. }, .. }) =
                &app.dialog
            {
                prompt.update(cx, |p, cx| p.set_value("Three-way test", window, cx));
                name.update(cx, |n, cx| n.set_value("keep-test", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "3-contestant run created", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).fan_out_runs.first().is_some_and(|r| r.contestants.len() == 3)
            })
        });

        let (run_id, winner, dirty_wt, busy_wt, busy_agent) = view.read_with(cx, |app, cx| {
            let run = &app.core.read(cx).fan_out_runs[0];
            (
                run.id.clone(),
                run.contestants[0].worktree_path.clone(),
                run.contestants[1].worktree_path.clone(),
                run.contestants[2].worktree_path.clone(),
                run.contestants[2].agent_id.clone().unwrap(),
            )
        });

        // Make contestant 1 dirty (uncommitted file), and contestant 2 busy (Working).
        std::fs::write(Path::new(&dirty_wt).join("wip.txt"), "uncommitted\n").unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.hosted.insert(
                    busy_agent,
                    Hosted {
                        address: "t-busy".into(),
                        worktree: busy_wt.clone(),
                        kind: "antigravity".into(),
                        state: Some("working".into()),
                        labelled_at: 0,
                        turn: 0,
                        seen_turn: 0,
                        session: None,
                        instance: None,
                        created_ms: 0,
                        pid: None,
                        notify_on_complete: true,
                    },
                );
            });
        });

        // Click "Keep this one" on winner.
        view.update_in(cx, |app, window, cx| {
            app.keep_contestant(run_id.clone(), winner.clone(), window, cx);
        });

        // Busy contestant is skipped with a notice; dirty contestant opens Archive dialog
        // requiring explicit dirty confirmation.
        eventually(cx, "archive confirmation opened for dirty contestant", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState {
                        dialog: Dialog::Archive {
                            worktree,
                            branch: ArchiveBranchState::Ready(_),
                            dirty_warning: Some(_),
                            dirty_confirmed: false,
                            ..
                        },
                        ..
                    }) if worktree.path == dirty_wt
                )
            })
        });

        view.read_with(cx, |app, _| {
            let notice = app.notice.clone_text().unwrap_or_default();
            assert!(notice.contains("busy"), "busy contestant must be reported: {notice}");
        });

        // Submitting without confirming dirty checkbox is refused!
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        view.read_with(cx, |app, _| {
            assert!(app.dialog.is_some(), "dialog stays open until dirty work is confirmed");
            assert!(Path::new(&dirty_wt).exists(), "dirty worktree must NOT be deleted");
        });

        // Confirm dirty checkbox, then submit -> deletes dirty_wt, keeps winner & busy_wt!
        view.update_in(cx, |app, window, cx| {
            if let Some(DialogState { dialog: Dialog::Archive { dirty_confirmed, .. }, .. }) =
                &mut app.dialog
            {
                *dirty_confirmed = true;
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "dirty contestant deleted after confirmation", |cx| {
            view.read_with(cx, |app, cx| {
                app.dialog.is_none()
                    && !app.core.read(cx).worktrees.values().flatten().any(|w| w.path == dirty_wt)
            })
        });
        assert!(!Path::new(&dirty_wt).exists(), "confirmed worktree removed");
        assert!(Path::new(&winner).exists(), "kept contestant preserved");
        assert!(Path::new(&busy_wt).exists(), "busy contestant never deleted");
    }

    /// Confirming either agrees to lose stashes too, so both have to name them.
    #[test]
    fn the_warning_names_stashes_also_where_it_could_not_be_told_if_there_are_any() {
        for submodules in [Some(true), None] {
            for has_uncommitted in [Some(false), Some(true), None] {
                let said = super::keep_dirty_warning(has_uncommitted, submodules).unwrap();
                assert!(said.contains("commits or stashes"), "{said}");
                let of_changes = said.contains("uncommitted changes");
                assert_eq!(of_changes, has_uncommitted != Some(false), "{said}");
            }
        }
        assert_eq!(super::keep_dirty_warning(Some(false), Some(false)), None);
    }

    #[test]
    fn the_question_about_losers_on_hosts_names_what_each_may_lose() {
        let loser = |name: &str, has_uncommitted, submodules| super::HostLoser {
            path: format!("ssh://box/{name}"),
            name: name.to_owned(),
            machine: "box".to_owned(),
            repo: "/app".to_owned(),
            there: format!("/{name}"),
            branch: Some(tempest_core::vcs::BranchAt {
                name: name.to_owned(),
                at: "0123456789abcdef0123456789abcdef01234567".to_owned(),
            }),
            has_uncommitted,
            submodules,
        };
        let clean = loser("clean", Some(false), Some(false));
        let said = super::host_losers_question("best", std::slice::from_ref(&clean));
        assert_eq!(
            said,
            "Kept best. These contestants' worktrees are removed from their hosts: clean on box."
        );
        let losers = [
            clean,
            loser("changed", Some(true), Some(false)),
            loser("stashed", Some(true), Some(true)),
            loser("ignored", Some(false), Some(true)),
            loser("unsure", None, None),
        ];
        let said = super::host_losers_question("best", &losers);
        assert!(said.contains(" changed, stashed, unsure may have uncommitted changes"), "{said}");
        let commits =
            " Submodules or other repositories in stashed, ignored, unsure may have commits";
        assert!(said.contains(commits), "{said}");
    }

    #[gpui_kit::test]
    fn keep_this_one_tells_of_a_submodules_stash_before_it_is_confirmed(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let worktrees_root = scratch.config.join("wt-root").to_string_lossy().into_owned();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                let mut manager = core.manager.as_ref().unwrap().lock();
                let mut config = manager.config().clone();
                config.worktree_root = worktrees_root.clone();
                manager.save_config(config).unwrap();
                drop(manager);
                core.config.worktree_root = worktrees_root;
            });
        });
        view.update_in(cx, |app, window, cx| {
            app.run_command("fan-out.start", window, cx);
            app.fan_out_add_contestant(window, cx);
            app.fan_out_add_contestant(window, cx);
            if let Some(DialogState { dialog: Dialog::FanOut { prompt, name, .. }, .. }) =
                &app.dialog
            {
                prompt.update(cx, |p, cx| p.set_value("Submodules", window, cx));
                name.update(cx, |n, cx| n.set_value("submodules", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "the run is made", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).fan_out_runs.first().is_some_and(|r| r.contestants.len() == 4)
            })
        });
        let (run_id, paths) = view.read_with(cx, |app, cx| {
            let run = &app.core.read(cx).fan_out_runs[0];
            let paths = run.contestants.iter().map(|it| it.worktree_path.clone());
            (run.id.clone(), paths.collect::<Vec<_>>())
        });

        // Two that have uncommitted changes, among them a submodule.
        let sh = |dir: &Path, script: &str| {
            let script = format!(
                "set -e; export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 \
                 GIT_AUTHOR_NAME=T GIT_AUTHOR_EMAIL=t@e.test GIT_COMMITTER_NAME=T \
                 GIT_COMMITTER_EMAIL=t@e.test\n{script}"
            );
            let mut shell = std::process::Command::new("sh");
            let out = shell.args(["-c", &script]).current_dir(dir).output().unwrap();
            assert!(out.status.success(), "{script}: {}", String::from_utf8_lossy(&out.stderr));
        };
        sh(
            &scratch.config,
            "git init -q library; cd library; echo a > a; git add a; git commit -q -m a",
        );
        let library = scratch.config.join("library").to_string_lossy().into_owned();
        let add = "git -c protocol.file.allow=always submodule --quiet add";
        let stash = "cd lib; echo stashed > a; git stash -q";
        for path in &paths[1..3] {
            sh(Path::new(path), &format!("{add} '{library}' lib"));
        }
        let (told, later) = (Path::new(&paths[1]), Path::new(&paths[2]));
        sh(told, stash);
        // And one that has none, but a stash in a folder that is ignored.
        let ignored = Path::new(&paths[3]);
        sh(
            ignored,
            &format!(
                "git clone -q '{library}' in/lib; echo in/ > .gitignore; git add .gitignore
                 git commit -q -m ignore; cd in; {stash}"
            ),
        );

        let asked_about = |path: &Path, cx: &mut gpui_kit::VisualTestContext| {
            let mut said = None;
            eventually(cx, "the dialog asks", |cx| {
                said = view.read_with(cx, |app, _| match &app.dialog {
                    Some(DialogState {
                        busy: false,
                        dialog:
                            Dialog::Archive {
                                worktree,
                                branch: ArchiveBranchState::Ready(_),
                                dirty_warning,
                                dirty_confirmed: false,
                                ..
                            },
                        ..
                    }) if Path::new(&worktree.path) == path => dirty_warning.clone(),
                    _ => None,
                });
                said.is_some()
            });
            said.unwrap()
        };
        let confirm = |cx: &mut gpui_kit::VisualTestContext| {
            view.update_in(cx, |app, window, cx| {
                if let Some(DialogState {
                    dialog: Dialog::Archive { dirty_confirmed, .. }, ..
                }) = &mut app.dialog
                {
                    *dirty_confirmed = true;
                }
                app.submit_dialog(window, cx);
            });
        };

        // It says so at once, and is confirmed with the changes.
        view.update_in(cx, |app, window, cx| {
            app.keep_contestant(run_id.clone(), paths[0].clone(), window, cx);
        });
        let said = asked_about(told, cx);
        assert!(said.contains("uncommitted changes"), "{said}");
        assert!(said.contains("A submodule or other repository in it has commits"), "{said}");
        confirm(cx);
        // The next one has none, and nothing is said of any.
        let said = asked_about(later, cx);
        assert!(said.contains("uncommitted changes") && !said.contains("submodule"), "{said}");
        assert!(!told.exists());

        // Until one turns up, which was not confirmed.
        sh(later, stash);
        confirm(cx);
        eventually(cx, "the dialog asks about the stash", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState {
                        busy: false,
                        dialog: Dialog::Archive { dirty_warning: Some(said), .. },
                        ..
                    }) if said.contains("a submodule or other repository in it has")
                )
            })
        });
        assert!(later.join("lib/.git").exists());
        confirm(cx);

        // Git would delete it without a word. Confirming it is not confirming that
        // changes are lost.
        let said = asked_about(ignored, cx);
        assert!(!later.exists());
        assert!(!said.contains("uncommitted") && said.contains("commits or stashes"), "{said}");
        std::fs::write(ignored.join("draft.txt"), "draft").unwrap();
        confirm(cx);
        eventually(cx, "the dialog asks about the draft", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState {
                        busy: false,
                        dialog: Dialog::Archive { dirty_warning: Some(said), .. },
                        ..
                    }) if said.contains("Uncommitted changes appeared")
                )
            })
        });
        assert!(ignored.join("in/lib/.git").exists());
        std::fs::remove_file(ignored.join("draft.txt")).unwrap();
        confirm(cx);
        eventually(cx, "it is deleted", |cx| view.read_with(cx, |app, _| app.dialog.is_none()));
        assert!(!ignored.exists() && Path::new(&paths[0]).exists());
    }

    #[gpui_kit::test]
    fn a_contestant_on_a_host_is_busy_while_its_agent_there_runs(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let there = "ssh://box/home/me/tempest/worktrees/app/a";
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                assert!(!core.is_worktree_agent_busy(there));
                core.hosted.insert(
                    "agent-a".into(),
                    Hosted {
                        address: "box/t-1".into(),
                        worktree: there.into(),
                        kind: "claude".into(),
                        state: Some("idle".into()),
                        labelled_at: 0,
                        turn: 0,
                        seen_turn: 0,
                        session: None,
                        instance: None,
                        created_ms: 0,
                        pid: None,
                        notify_on_complete: true,
                    },
                );
                // Running there is reason enough not to delete it.
                assert!(core.is_worktree_agent_busy(there));
                // One on another machine says nothing about a folder here.
                assert!(!core.is_worktree_agent_busy("/home/me/tempest/worktrees/app/a"));
            });
        });
        let kept = super::KeepContext {
            run_id: "r".into(),
            winner_path: there.into(),
            winner_name: "a".into(),
            winner_identity: super::WinnerIdentity::Host {
                machine: "box".into(),
                repo: "/app".into(),
                branch: "a".into(),
                there: "/home/me/tempest/worktrees/app/a".into(),
            },
            generation: 0,
            run_generation: 0,
        };
        assert!(kept.check_winner(None).unwrap_err().contains("could not be checked"));
    }

    #[gpui_kit::test]
    fn fan_out_is_refused_on_ssh_host_folders(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        view.update(cx, |app, _| {
            app.selected = Some("ssh://buildbox/srv/project".into());
        });
        view.update_in(cx, |app, window, cx| app.run_command("fan-out.start", window, cx));
        view.read_with(cx, |app, _| {
            assert!(app.dialog.is_none(), "dialog must not open on an SSH host folder");
            let notice = app.notice.clone_text().unwrap_or_default();
            assert!(!notice.is_empty(), "a clear notice must be shown");
        });
    }

    #[gpui_kit::test]
    fn fan_out_keep_blocks_busy_after_open_and_hookless_agent(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let worktrees_root = scratch.config.join("wt-root");
        let manager = view.read_with(cx, |app, cx| app.core.read(cx).manager.clone().unwrap());
        {
            let mut mgr = manager.lock();
            let mut cfg = mgr.config().clone();
            cfg.worktree_root = worktrees_root.to_string_lossy().into_owned();
            mgr.save_config(cfg).unwrap();
        }
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.worktree_root = worktrees_root.to_string_lossy().into_owned();
            });
        });

        // Create a clean 2-contestant run.
        view.update_in(cx, |app, window, cx| {
            app.run_command("fan-out.start", window, cx);
            if let Some(DialogState { dialog: Dialog::FanOut { prompt, name, .. }, .. }) =
                &app.dialog
            {
                prompt.update(cx, |p, cx| p.set_value("Two-way clean", window, cx));
                name.update(cx, |n, cx| n.set_value("busy-race", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "2-contestant run created", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).fan_out_runs.first().is_some_and(|r| r.contestants.len() == 2)
            })
        });
        let (run_id, winner, sibling, sibling_agent) = view.read_with(cx, |app, cx| {
            let run = &app.core.read(cx).fan_out_runs[0];
            (
                run.id.clone(),
                run.contestants[0].worktree_path.clone(),
                run.contestants[1].worktree_path.clone(),
                run.contestants[1].agent_id.clone().unwrap(),
            )
        });

        // 1) A live hookless agent (`state: None`, e.g. Pi) is blocked by Keep.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.hosted.insert(
                    sibling_agent.clone(),
                    Hosted {
                        address: "t-pi".into(),
                        worktree: sibling.clone(),
                        kind: "pi".into(),
                        state: None,
                        labelled_at: 0,
                        turn: 0,
                        seen_turn: 0,
                        session: None,
                        instance: None,
                        created_ms: 0,
                        pid: None,
                        notify_on_complete: true,
                    },
                );
            });
        });
        view.update_in(cx, |app, window, cx| {
            app.keep_contestant(run_id.clone(), winner.clone(), window, cx);
        });
        eventually(cx, "hookless live agent blocked", |cx| {
            view.read_with(cx, |app, _| {
                app.notice.as_deref().is_some_and(|n| n.contains("Skipped"))
            })
        });
        view.read_with(cx, |app, _| {
            assert!(app.dialog.is_none(), "hookless live agent must not open delete dialog");
        });
        assert!(Path::new(&sibling).exists());

        // 2) Clear hosted entry so sibling is clean and idle -> Delete dialog opens
        //    with `dirty_warning: None` and empty `keep_queue` (the exact 2-agent clean case).
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| core.hosted.clear());
            app.notice.clear();
            app.keep_contestant(run_id.clone(), winner.clone(), window, cx);
        });
        eventually(cx, "clean delete dialog opened", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState {
                        dialog: Dialog::Archive {
                            worktree,
                            branch: ArchiveBranchState::Ready(_),
                            from_keep: true,
                            dirty_warning: None,
                            ..
                        },
                        ..
                    }) if worktree.path == sibling
                )
            })
        });

        // Agent starts working AFTER the dialog opened -> submit must REFUSE!
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.hosted.insert(
                    sibling_agent.clone(),
                    Hosted {
                        address: "t-working".into(),
                        worktree: sibling.clone(),
                        kind: "codex".into(),
                        state: Some("working".into()),
                        labelled_at: 0,
                        turn: 0,
                        seen_turn: 0,
                        session: None,
                        instance: None,
                        created_ms: 0,
                        pid: None,
                        notify_on_complete: true,
                    },
                );
            });
            app.submit_dialog(window, cx);
        });
        view.read_with(cx, |app, _| {
            assert!(app.dialog.is_some(), "dialog stays open when agent became busy");
            let err = app.dialog.as_ref().and_then(|s| s.error.as_deref()).unwrap_or("");
            assert!(err.contains("running or busy"), "unexpected error: {err}");
        });
        assert!(Path::new(&sibling).exists(), "busy sibling must NOT be deleted");
    }

    #[gpui_kit::test]
    fn fan_out_keep_blocks_unsaved_editor_and_preserves_it(cx: &mut TestAppContext) {
        use tempest_core::pane::EditorType;

        let (scratch, view, cx) = app_on_repo(cx);
        let worktrees_root = scratch.config.join("wt-root");
        let manager = view.read_with(cx, |app, cx| app.core.read(cx).manager.clone().unwrap());
        {
            let mut mgr = manager.lock();
            let mut cfg = mgr.config().clone();
            cfg.worktree_root = worktrees_root.to_string_lossy().into_owned();
            mgr.save_config(cfg).unwrap();
        }
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.worktree_root = worktrees_root.to_string_lossy().into_owned();
            });
        });

        view.update_in(cx, |app, window, cx| {
            app.run_command("fan-out.start", window, cx);
            if let Some(DialogState { dialog: Dialog::FanOut { prompt, name, .. }, .. }) =
                &app.dialog
            {
                prompt.update(cx, |p, cx| p.set_value("Editor test", window, cx));
                name.update(cx, |n, cx| n.set_value("unsaved-test", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "run created", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).fan_out_runs.first().is_some_and(|r| r.contestants.len() == 2)
            })
        });
        let (run_id, winner, sibling) = view.read_with(cx, |app, cx| {
            let run = &app.core.read(cx).fan_out_runs[0];
            (
                run.id.clone(),
                run.contestants[0].worktree_path.clone(),
                run.contestants[1].worktree_path.clone(),
            )
        });

        // Open `notes.txt` in sibling in the built-in editor and make an unsaved edit.
        let file_path = Path::new(&sibling).join("notes.txt").to_string_lossy().into_owned();
        view.update_in(cx, |app, window, cx| {
            app.select_worktree(&sibling, window, cx);
            app.open_file(&file_path, None, Some(EditorType::BuiltIn), window, cx);
        });
        let tab_id = view.read_with(cx, |app, cx| {
            app.core.read(cx).trees[&sibling]
                .all_panes()
                .into_iter()
                .flat_map(|p| p.tabs.iter())
                .find(|t| t.editor_file_path.as_deref() == Some(file_path.as_str()))
                .unwrap()
                .id
                .clone()
        });
        eventually(cx, "editor loaded", |cx| {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .editors
                    .get(&tab_id)
                    .is_some_and(|ed| !ed.read(cx).text(cx).is_empty())
            })
        });
        let editor =
            view.read_with(cx, |app, cx| app.core.read(cx).editors.get(&tab_id).unwrap().clone());
        editor.update_in(cx, |ed, window, cx| ed.focus(window, cx));
        cx.run_until_parked();
        cx.simulate_input("unsaved ");
        cx.run_until_parked();
        assert!(editor.read_with(cx, |ed, _| ed.is_dirty()));

        // Open Compare view and click Keep on winner: sibling must be blocked,
        // NOT deleted, and its unsaved editor buffer must remain intact!
        view.update_in(cx, |app, window, cx| {
            app.open_fan_out_view(Some(run_id.clone()), window, cx);
            app.keep_contestant(run_id.clone(), winner.clone(), window, cx);
        });
        eventually(cx, "unsaved editor blocked notice", |cx| {
            view.read_with(cx, |app, _| {
                app.notice.as_deref().is_some_and(|n| n.contains("unsaved editor"))
            })
        });
        view.read_with(cx, |app, cx| {
            assert!(app.dialog.is_none());
            assert!(
                app.core.read(cx).editors.get(&tab_id).is_some_and(|ed| ed.read(cx).is_dirty())
            );
        });
        assert!(Path::new(&sibling).exists());
    }

    #[gpui_kit::test]
    fn fan_out_keep_refuses_newly_dirty_worktree_and_switches_to_dirty_confirmation(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let worktrees_root = scratch.config.join("wt-root");
        let manager = view.read_with(cx, |app, cx| app.core.read(cx).manager.clone().unwrap());
        {
            let mut mgr = manager.lock();
            let mut cfg = mgr.config().clone();
            cfg.worktree_root = worktrees_root.to_string_lossy().into_owned();
            mgr.save_config(cfg).unwrap();
        }
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.worktree_root = worktrees_root.to_string_lossy().into_owned();
            });
        });

        view.update_in(cx, |app, window, cx| {
            app.run_command("fan-out.start", window, cx);
            if let Some(DialogState { dialog: Dialog::FanOut { prompt, name, .. }, .. }) =
                &app.dialog
            {
                prompt.update(cx, |p, cx| p.set_value("Dirty TOCTOU", window, cx));
                name.update(cx, |n, cx| n.set_value("toctou-run", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "run created", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).fan_out_runs.first().is_some_and(|r| r.contestants.len() == 2)
            })
        });
        let (run_id, winner, sibling) = view.read_with(cx, |app, cx| {
            let run = &app.core.read(cx).fan_out_runs[0];
            (
                run.id.clone(),
                run.contestants[0].worktree_path.clone(),
                run.contestants[1].worktree_path.clone(),
            )
        });

        // Open Keep delete dialog while sibling is CLEAN.
        view.update_in(cx, |app, window, cx| {
            app.keep_contestant(run_id.clone(), winner.clone(), window, cx);
        });
        eventually(cx, "clean delete dialog opened", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState {
                        dialog: Dialog::Archive {
                            worktree,
                            branch: ArchiveBranchState::Ready(_),
                            dirty_warning: None,
                            ..
                        },
                        ..
                    }) if worktree.path == sibling
                )
            })
        });

        // Write an untracked file AFTER the dialog opened!
        let new_file = Path::new(&sibling).join("last-second.txt");
        std::fs::write(&new_file, "important work\n").unwrap();

        // Submitting clean delete MUST fail and switch the open dialog to explicit dirty confirmation!
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "dialog switches to explicit dirty confirmation", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState {
                        busy: false,
                        dialog: Dialog::Archive {
                            dirty_warning: Some(_),
                            dirty_confirmed: false,
                            ..
                        },
                        ..
                    })
                )
            })
        });
        assert!(new_file.is_file(), "newly dirty worktree must NOT be removed unconfirmed");
        view.read_with(cx, |app, cx| {
            assert!(
                app.core.read(cx).trees.contains_key(&sibling),
                "tabs preserved when clean delete refused"
            );
        });

        // After explicitly checking the dirty checkbox, deletion succeeds.
        view.update_in(cx, |app, window, cx| {
            if let Some(DialogState { dialog: Dialog::Archive { dirty_confirmed, .. }, .. }) =
                &mut app.dialog
            {
                *dirty_confirmed = true;
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "confirmed dirty sibling deleted", |cx| {
            view.read_with(cx, |app, _| app.dialog.is_none() && !Path::new(&sibling).exists())
        });
    }

    #[gpui_kit::test]
    fn fan_out_keep_ignores_reused_worktree_path(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let worktrees_root = scratch.config.join("wt-root");
        let manager = view.read_with(cx, |app, cx| app.core.read(cx).manager.clone().unwrap());
        {
            let mut mgr = manager.lock();
            let mut cfg = mgr.config().clone();
            cfg.worktree_root = worktrees_root.to_string_lossy().into_owned();
            mgr.save_config(cfg).unwrap();
        }
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.worktree_root = worktrees_root.to_string_lossy().into_owned();
            });
        });

        view.update_in(cx, |app, window, cx| {
            app.run_command("fan-out.start", window, cx);
            if let Some(DialogState { dialog: Dialog::FanOut { prompt, name, .. }, .. }) =
                &app.dialog
            {
                prompt.update(cx, |p, cx| p.set_value("Identity test", window, cx));
                name.update(cx, |n, cx| n.set_value("reuse-run", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "run created", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).fan_out_runs.first().is_some_and(|r| r.contestants.len() == 2)
            })
        });
        let (repo_id, run_id, winner, sibling_id, sibling_name, sibling_path) =
            view.read_with(cx, |app, cx| {
                let run = &app.core.read(cx).fan_out_runs[0];
                (
                    run.repo_id.clone(),
                    run.id.clone(),
                    run.contestants[0].worktree_path.clone(),
                    run.contestants[1].worktree_id.clone(),
                    run.contestants[1].worktree_name.clone(),
                    run.contestants[1].worktree_path.clone(),
                )
            });

        // Archive sibling and immediately create a brand-new unrelated worktree at the same path!
        {
            let mut mgr = manager.lock();
            mgr.archive_worktree(&sibling_id, false).unwrap();
            let replacement = mgr
                .create_worktree(&repo_id, &sibling_name, Some("unrelated-work"), false)
                .unwrap();
            assert_eq!(replacement.worktree.path, sibling_path);
            let refreshed = mgr.worktrees(&repo_id);
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, _| {
                    core.worktrees.insert(repo_id.clone(), refreshed);
                });
            });
        }

        // Click Keep on winner in the old run -> replacement worktree has a new
        // filesystem identity so Keep must treat the old contestant as already
        // gone and NOT offer to delete the replacement!
        view.update_in(cx, |app, window, cx| {
            app.keep_contestant(run_id.clone(), winner.clone(), window, cx);
        });
        eventually(cx, "keep completed with no sibling delete dialog", |cx| {
            view.read_with(cx, |app, _| {
                app.notice.as_deref().is_some_and(|n| n.contains("No other contestant"))
            })
        });
        view.read_with(cx, |app, _| {
            assert!(app.dialog.is_none());
        });
        assert!(Path::new(&sibling_path).exists(), "replacement worktree must remain untouched");
    }

    #[gpui_kit::test]
    fn fan_out_refuses_live_no_daemon_mode_before_creating_worktrees(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let worktrees_root = scratch.config.join("wt-root");
        let manager = view.read_with(cx, |app, cx| app.core.read(cx).manager.clone().unwrap());
        {
            let mut mgr = manager.lock();
            let mut cfg = mgr.config().clone();
            cfg.worktree_root = worktrees_root.to_string_lossy().into_owned();
            mgr.save_config(cfg).unwrap();
        }
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.worktree_root = worktrees_root.to_string_lossy().into_owned();
                core.live = true;
                core.host = None;
            });
        });

        let before =
            view.read_with(cx, |app, cx| app.core.read(cx).worktrees.values().flatten().count());
        view.update_in(cx, |app, window, cx| {
            app.run_command("fan-out.start", window, cx);
            if let Some(DialogState { dialog: Dialog::FanOut { prompt, .. }, .. }) = &app.dialog {
                prompt.update(cx, |p, cx| p.set_value("Should be refused", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        view.read_with(cx, |app, cx| {
            let err = app.dialog.as_ref().and_then(|s| s.error.as_deref()).unwrap_or("");
            assert!(err.contains("herdr-core"), "expected herdr-core error, got: {err}");
            let core = app.core.read(cx);
            assert_eq!(core.worktrees.values().flatten().count(), before);
            assert!(core.fan_out_runs.is_empty());
        });
    }

    #[gpui_kit::test]
    fn fan_out_dialog_keyboard_focus_and_return_handling(cx: &mut TestAppContext) {
        use gpui_kit::{KeyDownEvent, KeyUpEvent, Keystroke};

        use super::super::dialogs::FanOutBaseChoice;

        let press_key = |cx: &mut gpui_kit::VisualTestContext, key: &'static str| {
            let keystroke = Keystroke::parse(key).unwrap();
            cx.simulate_event(KeyDownEvent {
                keystroke: keystroke.clone(),
                is_held: false,
                prefer_character_input: false,
            });
            cx.simulate_event(KeyUpEvent { keystroke });
            cx.run_until_parked();
        };

        let (_scratch, view, cx) = app_on_repo(cx);
        view.update_in(cx, |app, window, cx| app.run_command("fan-out.start", window, cx));
        cx.run_until_parked();

        // Opening Dialog::FanOut focuses the Prompt textarea so the user can type immediately.
        cx.update(|window, cx| {
            let Some(DialogState { dialog: Dialog::FanOut { prompt, .. }, .. }) =
                &view.read(cx).dialog
            else {
                panic!("expected Dialog::FanOut");
            };
            assert!(prompt.read(cx).focus_handle(cx).is_focused(window));
        });

        // Start keyboard Tab traversal from the single-line Run name field.
        view.update_in(cx, |app, window, cx| {
            if let Some(DialogState { dialog: Dialog::FanOut { name, .. }, .. }) = &app.dialog {
                name.update(cx, |n, cx| n.focus(window, cx));
            }
        });
        cx.run_until_parked();

        // Tabbing through base buttons (`Trunk`, `Current head`, `Branch / ref`),
        // `Add contestant`, and agent-kind buttons activates them with Enter
        // without prematurely submitting the form!
        let mut switched_base = false;
        let mut added_contestant = false;
        let mut changed_agent_kind = false;
        for _ in 0..16 {
            cx.simulate_keystrokes("tab");
            cx.run_until_parked();
            let in_input = cx.update(|window, cx| {
                let app = view.read(cx);
                let Some(DialogState {
                    focus,
                    dialog: Dialog::FanOut { prompt, name, branch, contestants, .. },
                    ..
                }) = &app.dialog
                else {
                    panic!("dialog closed unexpectedly");
                };
                assert!(focus.contains_focused(window, cx), "Tab must stay trapped inside dialog");
                prompt.read(cx).focus_handle(cx).is_focused(window)
                    || name.read(cx).focus_handle(cx).is_focused(window)
                    || branch.read(cx).focus_handle(cx).is_focused(window)
                    || contestants.iter().any(|row| {
                        row.model.read(cx).focus_handle(cx).is_focused(window)
                            || row.effort.read(cx).focus_handle(cx).is_focused(window)
                    })
            });
            if in_input {
                continue;
            }
            let (before_base, before_count, before_agent0) = view.read_with(cx, |app, _| {
                let Some(DialogState {
                    dialog: Dialog::FanOut { base_choice, contestants, .. },
                    ..
                }) = &app.dialog
                else {
                    unreachable!()
                };
                (*base_choice, contestants.len(), contestants[0].agent)
            });
            press_key(cx, "enter");
            view.read_with(cx, |app, _| {
                let state = app.dialog.as_ref().expect("dialog remains open");
                assert_eq!(
                    state.error, None,
                    "Enter on a focused button must not trigger whole-form submission"
                );
                let Dialog::FanOut { base_choice, contestants, .. } = &state.dialog else {
                    unreachable!()
                };
                if *base_choice != before_base {
                    switched_base = true;
                }
                if contestants.len() > before_count {
                    added_contestant = true;
                }
                if contestants[0].agent != before_agent0 {
                    changed_agent_kind = true;
                }
            });
            if switched_base && added_contestant && changed_agent_kind {
                break;
            }
        }
        assert!(switched_base, "keyboard Enter on base button must change base choice");
        assert!(added_contestant, "keyboard Enter on Add contestant button must add a row");
        assert!(changed_agent_kind, "keyboard Enter on agent-kind button must change agent");
        // Verify base choice was indeed switched away from Trunk.
        view.read_with(cx, |app, _| {
            let Some(DialogState { dialog: Dialog::FanOut { base_choice, .. }, .. }) = &app.dialog
            else {
                unreachable!()
            };
            assert_ne!(*base_choice, FanOutBaseChoice::Trunk);
        });

        // Focusing the single-line Run name input and pressing Enter DOES submit.
        view.update_in(cx, |app, window, cx| {
            if let Some(DialogState { dialog: Dialog::FanOut { name, .. }, .. }) = &app.dialog {
                name.update(cx, |n, cx| n.focus(window, cx));
            }
        });
        cx.run_until_parked();
        press_key(cx, "enter");
        view.read_with(cx, |app, _| {
            let err = app.dialog.as_ref().and_then(|s| s.error.as_deref()).unwrap_or("");
            assert!(
                err.contains("Invalid branch") || err.contains("Prompt"),
                "Enter in single-line field must submit: {err}"
            );
        });
    }

    #[gpui_kit::test]
    fn fan_out_keep_rechecks_busy_and_unsaved_after_archive_script(cx: &mut TestAppContext) {
        use tempest_core::pane::EditorType;

        let (scratch, view, cx) = app_on_repo(cx);
        let worktrees_root = scratch.config.join("wt-root");
        let ran_file = scratch.config.join("archive-ran");
        let repo_path = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].path.clone());
        let manager = view.read_with(cx, |app, cx| app.core.read(cx).manager.clone().unwrap());
        {
            let mut mgr = manager.lock();
            let mut cfg = mgr.config().clone();
            cfg.worktree_root = worktrees_root.to_string_lossy().into_owned();
            mgr.save_config(cfg).unwrap();
            let mut settings = mgr.repo_settings(&repo_path);
            settings.archive_script = format!("echo ran >> '{}'", ran_file.display());
            mgr.save_repo_settings(&repo_path, &settings).unwrap();
        }
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.worktree_root = worktrees_root.to_string_lossy().into_owned();
            });
        });

        // Start a clean 2-contestant run.
        view.update_in(cx, |app, window, cx| {
            app.run_command("fan-out.start", window, cx);
            if let Some(DialogState { dialog: Dialog::FanOut { prompt, name, .. }, .. }) =
                &app.dialog
            {
                prompt.update(cx, |p, cx| p.set_value("Archive quiescence test", window, cx));
                name.update(cx, |n, cx| n.set_value("gated-keep", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "2-contestant run created", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).fan_out_runs.first().is_some_and(|r| r.contestants.len() == 2)
            })
        });
        let (run_id, winner, sibling, sibling_agent) = view.read_with(cx, |app, cx| {
            let run = &app.core.read(cx).fan_out_runs[0];
            (
                run.id.clone(),
                run.contestants[0].worktree_path.clone(),
                run.contestants[1].worktree_path.clone(),
                run.contestants[1].agent_id.clone().unwrap(),
            )
        });

        // Open a clean built-in editor tab in sibling (NOT dirty yet).
        let file_path = Path::new(&sibling).join("notes.txt").to_string_lossy().into_owned();
        view.update_in(cx, |app, window, cx| {
            app.select_worktree(&sibling, window, cx);
            app.open_file(&file_path, None, Some(EditorType::BuiltIn), window, cx);
        });
        let tab_id = view.read_with(cx, |app, cx| {
            app.core.read(cx).trees[&sibling]
                .all_panes()
                .into_iter()
                .flat_map(|p| p.tabs.iter())
                .find(|t| t.editor_file_path.as_deref() == Some(file_path.as_str()))
                .unwrap()
                .id
                .clone()
        });
        eventually(cx, "editor loaded", |cx| {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .editors
                    .get(&tab_id)
                    .is_some_and(|ed| !ed.read(cx).text(cx).is_empty())
            })
        });

        // Trigger Keep on winner -> Archive dialog opens for clean sibling.
        view.update_in(cx, |app, window, cx| {
            app.open_fan_out_view(Some(run_id.clone()), window, cx);
            app.keep_contestant(run_id.clone(), winner.clone(), window, cx);
        });
        eventually(cx, "archive dialog ready", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState {
                        dialog: Dialog::Archive {
                            worktree,
                            branch: ArchiveBranchState::Ready(_),
                            from_keep: true,
                            ..
                        },
                        ..
                    }) if worktree.path == sibling
                )
            })
        });

        // Case A: Submit passes pre-submit checks and enters Phase 1 (busy=true).
        // Before Phase 1 completes, Escape/Cancel is blocked while busy, and the
        // sibling's agent transitions to `working`. After the archive script finishes,
        // the post-script quiescence gate MUST refuse Phase 2 deletion!
        view.update_in(cx, |app, window, cx| {
            app.submit_dialog(window, cx);
            assert!(app.dialog.as_ref().is_some_and(|s| s.busy));
            app.close_dialog(window, cx);
            assert!(app.dialog.is_some(), "busy Keep dialog must refuse Escape/Cancel");
            app.core.update(cx, |core, _| {
                core.mark_keep_deleting(sibling.clone());
                core.hosted.insert(
                    sibling_agent.clone(),
                    Hosted {
                        address: "t-mid-script".into(),
                        worktree: sibling.clone(),
                        kind: "codex".into(),
                        state: Some("working".into()),
                        labelled_at: 0,
                        turn: 0,
                        seen_turn: 0,
                        session: None,
                        instance: None,
                        created_ms: 0,
                        pid: None,
                        notify_on_complete: true,
                    },
                );
            });
        });
        eventually(cx, "quiescence gate refused busy agent after archive script", |cx| {
            view.read_with(cx, |app, _| {
                app.dialog.as_ref().is_some_and(|s| {
                    !s.busy && s.error.as_deref().is_some_and(|e| e.contains("busy"))
                })
            })
        });
        assert!(ran_file.is_file(), "Phase 1 archive script ran before quiescence gate");
        assert!(Path::new(&sibling).exists(), "sibling must NOT be deleted when agent went busy");
        view.read_with(cx, |app, cx| {
            assert!(
                app.core.read(cx).keep_deleting_worktrees.contains(&sibling),
                "gate refusal before Phase 2 must not clear another operation's deletion guard"
            );
        });

        // Retrying in the same dialog after the archive script succeeded must not
        // run the script a second time, even when another gate check refuses it.
        let editor =
            view.read_with(cx, |app, cx| app.core.read(cx).editors.get(&tab_id).unwrap().clone());
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.unmark_keep_deleting(&sibling);
                core.hosted.clear();
            });
            app.submit_dialog(window, cx);
            assert!(app.dialog.as_ref().is_some_and(|s| s.busy));
        });
        editor.update_in(cx, |ed, window, cx| {
            ed.set_text_for_test("late unsaved edit\n", window, cx);
        });
        assert!(editor.read_with(cx, |ed, _| ed.is_dirty()));
        eventually(cx, "quiescence gate refused unsaved editor on retry", |cx| {
            view.read_with(cx, |app, _| {
                app.dialog.as_ref().is_some_and(|s| {
                    !s.busy && s.error.as_deref().is_some_and(|e| e.contains("unsaved editor"))
                })
            })
        });
        assert_eq!(
            std::fs::read_to_string(&ran_file).unwrap().lines().count(),
            1,
            "retrying in the same dialog must skip an archive script that already succeeded"
        );
        assert!(Path::new(&sibling).exists(), "sibling must NOT be deleted with new dirty editor");
        assert!(editor.read_with(cx, |ed, _| ed.is_dirty()), "dirty editor must remain intact");

        // Case B: Reopen Keep dialog with a fresh clean editor, submit -> dirty the
        // editor AFTER Submit while Phase 1 runs -> after the archive script finishes,
        // the post-script quiescence gate MUST refuse Phase 2 and preserve the buffer!
        editor.update_in(cx, |ed, window, cx| ed.reload_for_test(window, cx));
        eventually(cx, "editor reloaded clean", |cx| !editor.read_with(cx, |ed, _| ed.is_dirty()));
        let _ = std::fs::remove_file(&ran_file);
        view.update_in(cx, |app, window, cx| {
            app.close_dialog(window, cx);
            app.keep_contestant(run_id.clone(), winner.clone(), window, cx);
        });
        eventually(cx, "archive dialog reopened for Case B", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState {
                        dialog: Dialog::Archive {
                            worktree,
                            branch: ArchiveBranchState::Ready(_),
                            from_keep: true,
                            ..
                        },
                        ..
                    }) if worktree.path == sibling
                )
            })
        });
        view.update_in(cx, |app, window, cx| {
            app.submit_dialog(window, cx);
            assert!(app.dialog.as_ref().is_some_and(|s| s.busy));
        });
        editor.update_in(cx, |ed, window, cx| {
            ed.set_text_for_test("late unsaved edit\n", window, cx);
        });
        assert!(editor.read_with(cx, |ed, _| ed.is_dirty()));
        eventually(cx, "quiescence gate refused unsaved editor after archive script", |cx| {
            view.read_with(cx, |app, _| {
                app.dialog.as_ref().is_some_and(|s| {
                    !s.busy && s.error.as_deref().is_some_and(|e| e.contains("unsaved editor"))
                })
            })
        });
        assert!(ran_file.is_file(), "Phase 1 archive script ran before quiescence gate");
        assert!(Path::new(&sibling).exists(), "sibling must NOT be deleted with new dirty editor");
        assert!(editor.read_with(cx, |ed, _| ed.is_dirty()), "dirty editor must remain intact");

        // Case C: Reopen Keep dialog with a script that makes a worktree inside and
        // writes a file. The nested worktree stops it, deleting the file is asked
        // about, and a locked worktree fails Phase 2 removal. Trying again in the
        // same dialog goes on from there each time: the script runs only once.
        drop(editor);
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| core.editors.remove(&tab_id));
            app.close_dialog(window, cx);
            app.keep_contestant(run_id.clone(), winner.clone(), window, cx);
        });
        eventually(cx, "archive dialog reopened for Case C", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState {
                        dialog: Dialog::Archive {
                            worktree,
                            branch: ArchiveBranchState::Ready(_),
                            from_keep: true,
                            ..
                        },
                        ..
                    }) if worktree.path == sibling
                )
            })
        });
        let _ = std::fs::remove_file(&ran_file);
        std::fs::write(scratch.repo.join(".git/info/exclude"), ".claude/\n").unwrap();
        let script = format!(
            "git worktree add -q --detach .claude/child; echo hello > handoff.txt; echo ran >> '{}'",
            ran_file.display()
        );
        super::super::test_support::set_archive_script(&scratch, &script, &view, cx);
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "the worktree inside stops it", |cx| {
            view.read_with(cx, |app, _| {
                app.dialog.as_ref().is_some_and(|s| {
                    !s.busy
                        && s.error.as_deref().is_some_and(|e| {
                            e.contains("it holds other worktrees (\".claude/child\")")
                        })
                })
            })
        });
        let child = Path::new(&sibling).join(".claude/child");
        assert!(child.exists());
        super::super::test_support::git(
            &scratch.repo,
            &["worktree", "remove", "--force", &child.to_string_lossy()],
        );
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "changes from the script are asked about", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState {
                        busy: false,
                        dialog: Dialog::Archive { dirty_warning: Some(warning), .. },
                        ..
                    }) if warning.contains("archive script may have written them")
                )
            })
        });
        assert!(Path::new(&sibling).join("handoff.txt").exists());
        super::super::test_support::git(Path::new(&sibling), &["worktree", "lock", "."]);
        view.update_in(cx, |app, window, cx| {
            let Some(DialogState { dialog: Dialog::Archive { dirty_confirmed, .. }, .. }) =
                &mut app.dialog
            else {
                panic!("the dialog is open");
            };
            *dirty_confirmed = true;
            app.submit_dialog(window, cx);
        });
        eventually(cx, "locked worktree fails Phase 2 removal", |cx| {
            view.read_with(cx, |app, _| {
                app.dialog.as_ref().is_some_and(|s| !s.busy && s.error.is_some())
            })
        });
        assert!(Path::new(&sibling).exists());
        assert_eq!(std::fs::read_to_string(&ran_file).unwrap().lines().count(), 1);

        super::super::test_support::git(Path::new(&sibling), &["worktree", "unlock", "."]);
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "the sibling is deleted", |_| !Path::new(&sibling).exists());
        assert_eq!(std::fs::read_to_string(&ran_file).unwrap().lines().count(), 1);
    }

    #[gpui_kit::test]
    fn fan_out_keep_refuses_legacy_record_without_worktree_identity(cx: &mut TestAppContext) {
        use tempest_core::fan_out::{FanOutContestant, FanOutRun};

        let (scratch, view, cx) = app_on_repo(cx);
        let worktrees_root = scratch.config.join("wt-root");
        let (repo_id, repo_path, repo_name, manager) = view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            (
                core.repos[0].id.clone(),
                core.repos[0].path.clone(),
                core.repos[0].name.clone(),
                core.manager.clone().unwrap(),
            )
        });
        let (wt_a, wt_b) = {
            let mut mgr = manager.lock();
            let mut cfg = mgr.config().clone();
            cfg.worktree_root = worktrees_root.to_string_lossy().into_owned();
            mgr.save_config(cfg).unwrap();
            let a = mgr.create_worktree(&repo_id, "legacy-a", Some("legacy-a"), false).unwrap();
            let b = mgr.create_worktree(&repo_id, "legacy-b", Some("legacy-b"), false).unwrap();
            let all = mgr.worktrees(&repo_id);
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, _| {
                    core.config.worktree_root = worktrees_root.to_string_lossy().into_owned();
                    core.worktrees.insert(repo_id.clone(), all);
                });
            });
            (a.worktree, b.worktree)
        };

        // Persist a legacy run record whose contestants have `worktree_identity: None`.
        let legacy_run = FanOutRun {
            id: "legacy-run".into(),
            name: "legacy".into(),
            repo_id: repo_id.clone(),
            repo_path,
            repo_name,
            prompt: "Old run".into(),
            base_label: "main".into(),
            base_commit: git_head(&scratch.worktree),
            created_at_ms: 1_700_000_000_000,
            kept_worktree_path: None,
            contestants: vec![
                FanOutContestant {
                    host_repo: None,
                    id: "la".into(),
                    agent: AgentKind::Claude,
                    model: None,
                    effort: None,
                    worktree_id: wt_a.id.clone(),
                    worktree_name: wt_a.name.clone(),
                    worktree_path: wt_a.path.clone(),
                    branch_name: "legacy-a".into(),
                    worktree_identity: None,
                    agent_id: None,
                    prepare_error: None,
                    launch_error: None,
                    worktree_include: None,
                },
                FanOutContestant {
                    host_repo: None,
                    id: "lb".into(),
                    agent: AgentKind::Codex,
                    model: None,
                    effort: None,
                    worktree_id: wt_b.id.clone(),
                    worktree_name: wt_b.name.clone(),
                    worktree_path: wt_b.path.clone(),
                    branch_name: "legacy-b".into(),
                    worktree_identity: None,
                    agent_id: None,
                    prepare_error: None,
                    launch_error: None,
                    worktree_include: None,
                },
            ],
        };
        let paths = tempest_core::config::Paths::new(&scratch.config);
        FanOutStore::append_run(&paths, legacy_run.clone()).unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.fan_out_runs = vec![legacy_run];
            });
        });

        // Legacy run remains viewable in Compare, yet destructive Keep is refused
        // when creation identity was not recorded!
        view.update_in(cx, |app, window, cx| {
            app.open_fan_out_view(Some("legacy-run".into()), window, cx);
            app.keep_contestant("legacy-run".into(), wt_a.path.clone(), window, cx);
        });
        eventually(cx, "legacy Keep refused cleanly", |cx| {
            view.read_with(cx, |app, _| {
                app.notice.as_deref().is_some_and(|n| n.contains("identity was not recorded"))
            })
        });
        view.read_with(cx, |app, cx| {
            assert!(app.dialog.is_none());
            assert_eq!(app.fan_out_view.as_ref().unwrap().read(cx).run_count(), 1);
        });
        assert!(Path::new(&wt_b.path).exists(), "replacement/legacy sibling must remain untouched");
    }

    #[gpui_kit::test]
    fn fan_out_completion_merges_into_existing_tree_preserving_adopted_tab_and_dirty_editor(
        cx: &mut TestAppContext,
    ) {
        use tempest_core::pane::{EditorType, Pane, PaneNode, PaneTab};

        let (scratch, view, cx) = app_on_repo(cx);
        let wt_path = scratch.worktree.clone();
        let file_path = Path::new(&wt_path).join("notes.txt").to_string_lossy().into_owned();

        // Simulate herdr-core having already adopted agent tab `agent-42` AND the
        // user opening + editing a built-in editor tab in the same worktree before
        // `submit_fan_out_dialog` finishes reconciling.
        let mut adopted_tab = PaneTab::new(AgentKind::Claude.to_pane_tab_kind(), "Claude");
        adopted_tab.terminal_id = Some("agent-42".into());
        adopted_tab.reattach = true;
        let adopted_tab_id = adopted_tab.id.clone();

        view.update_in(cx, |app, window, cx| {
            let pane = Pane::new(Some(adopted_tab));
            let pane_id = pane.id.clone();
            app.core.update(cx, |core, _| {
                core.trees.insert(wt_path.clone(), PaneNode::Leaf(pane));
            });
            app.focused_panes.insert(wt_path.clone(), pane_id);
            app.select_worktree(&wt_path, window, cx);
            app.open_file(&file_path, None, Some(EditorType::BuiltIn), window, cx);
        });
        let editor_tab_id = view.read_with(cx, |app, cx| {
            app.core.read(cx).trees[&wt_path]
                .all_panes()
                .into_iter()
                .flat_map(|p| p.tabs.iter())
                .find(|t| t.editor_file_path.as_deref() == Some(file_path.as_str()))
                .unwrap()
                .id
                .clone()
        });
        eventually(cx, "editor loaded", |cx| {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .editors
                    .get(&editor_tab_id)
                    .is_some_and(|ed| !ed.read(cx).text(cx).is_empty())
            })
        });
        let editor = view.read_with(cx, |app, cx| {
            app.core.read(cx).editors.get(&editor_tab_id).unwrap().clone()
        });
        editor.update_in(cx, |ed, window, cx| ed.focus(window, cx));
        cx.run_until_parked();
        cx.simulate_input("unsaved work ");
        cx.run_until_parked();
        assert!(editor.read_with(cx, |ed, _| ed.is_dirty()));

        // Now reconcile the fan-out tab for the SAME `terminal_id`: must NOT drop
        // the editor tab or overwrite the already-adopted tab!
        let mut duplicate = PaneTab::new(AgentKind::Claude.to_pane_tab_kind(), "Claude");
        duplicate.terminal_id = Some("agent-42".into());
        duplicate.reattach = true;
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.reconcile_fan_out_tab(wt_path.clone(), duplicate, None, cx);
            });
        });

        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let tabs: Vec<&PaneTab> =
                core.trees[&wt_path].all_panes().into_iter().flat_map(|p| p.tabs.iter()).collect();
            assert_eq!(tabs.len(), 2, "must preserve both adopted tab and editor tab");
            assert!(tabs.iter().any(|t| t.id == adopted_tab_id), "adopted tab id preserved");
            assert!(tabs.iter().any(|t| t.id == editor_tab_id), "editor tab preserved");
            assert!(
                core.editors.get(&editor_tab_id).is_some_and(|ed| ed.read(cx).is_dirty()),
                "unsaved editor text preserved"
            );
        });
    }

    #[gpui_kit::test]
    fn fan_out_keep_refuses_delete_if_winner_removed_or_post_lock_busy(cx: &mut TestAppContext) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let (scratch, view, cx) = app_on_repo(cx);
        let worktrees_root = scratch.config.join("wt-root");
        let manager = view.read_with(cx, |app, cx| app.core.read(cx).manager.clone().unwrap());
        {
            let mut mgr = manager.lock();
            let mut cfg = mgr.config().clone();
            cfg.worktree_root = worktrees_root.to_string_lossy().into_owned();
            mgr.save_config(cfg).unwrap();
        }
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.worktree_root = worktrees_root.to_string_lossy().into_owned();
            });
        });

        // Start a clean 2-contestant run.
        view.update_in(cx, |app, window, cx| {
            app.run_command("fan-out.start", window, cx);
            if let Some(DialogState { dialog: Dialog::FanOut { prompt, name, .. }, .. }) =
                &app.dialog
            {
                prompt.update(cx, |p, cx| p.set_value("Winner + post-lock test", window, cx));
                name.update(cx, |n, cx| n.set_value("winner-gate", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "2-contestant run created", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).fan_out_runs.first().is_some_and(|r| r.contestants.len() == 2)
            })
        });
        let (run_id, winner, winner_id, sibling) = view.read_with(cx, |app, cx| {
            let run = &app.core.read(cx).fan_out_runs[0];
            (
                run.id.clone(),
                run.contestants[0].worktree_path.clone(),
                run.contestants[0].worktree_id.clone(),
                run.contestants[1].worktree_path.clone(),
            )
        });

        // Open Keep delete dialog for clean sibling.
        view.update_in(cx, |app, window, cx| {
            app.open_fan_out_view(Some(run_id.clone()), window, cx);
            app.keep_contestant(run_id.clone(), winner.clone(), window, cx);
        });
        eventually(cx, "archive dialog opened for sibling", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState {
                        dialog: Dialog::Archive {
                            worktree,
                            branch: ArchiveBranchState::Ready(_),
                            from_keep: true,
                            ..
                        },
                        ..
                    }) if worktree.path == sibling
                )
            })
        });

        // 1) Simulate an idle-to-working transition occurring right after Phase 2
        //    acquires `manager.lock()` -> Phase 2 MUST refuse deletion!
        let became_busy = Arc::new(AtomicBool::new(true));
        let busy_flag = became_busy.clone();
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.keep_post_lock_busy_probe =
                    Some(Arc::new(move |_| busy_flag.load(Ordering::SeqCst)));
            });
            app.submit_dialog(window, cx);
        });
        eventually(cx, "post-lock busy transition refused deletion", |cx| {
            view.read_with(cx, |app, _| {
                app.dialog.as_ref().is_some_and(|s| {
                    !s.busy && s.error.as_deref().is_some_and(|e| e.contains("busy"))
                })
            })
        });
        assert!(Path::new(&sibling).exists(), "sibling must survive post-lock busy transition");

        // 2) Clear post-lock busy probe, then remove the WINNER on disk while the
        //    sibling's Delete dialog is still open -> Submit MUST refuse deleting
        //    the only surviving contestant!
        became_busy.store(false, Ordering::SeqCst);
        {
            let mut mgr = manager.lock();
            mgr.archive_worktree(&winner_id, false).unwrap();
        }
        assert!(!Path::new(&winner).exists());
        view.update_in(cx, |app, window, cx| {
            app.submit_dialog(window, cx);
        });
        eventually(cx, "missing winner refused sibling deletion", |cx| {
            view.read_with(cx, |app, _| {
                app.dialog.as_ref().is_some_and(|s| {
                    !s.busy && s.error.as_deref().is_some_and(|e| e.contains("kept worktree"))
                })
            })
        });
        assert!(
            Path::new(&sibling).exists(),
            "last surviving contestant must NOT be deleted when winner vanished"
        );
    }

    #[gpui_kit::test]
    fn fan_out_keep_refuses_delete_in_live_no_daemon_mode(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let worktrees_root = scratch.config.join("wt-root");
        let manager = view.read_with(cx, |app, cx| app.core.read(cx).manager.clone().unwrap());
        {
            let mut mgr = manager.lock();
            let mut cfg = mgr.config().clone();
            cfg.worktree_root = worktrees_root.to_string_lossy().into_owned();
            mgr.save_config(cfg).unwrap();
        }
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.worktree_root = worktrees_root.to_string_lossy().into_owned();
            });
        });

        // Start and persist a real 2-contestant run while test in-process mode is on.
        view.update_in(cx, |app, window, cx| {
            app.run_command("fan-out.start", window, cx);
            if let Some(DialogState { dialog: Dialog::FanOut { prompt, name, .. }, .. }) =
                &app.dialog
            {
                prompt.update(cx, |p, cx| p.set_value("No-daemon keep guard", window, cx));
                name.update(cx, |n, cx| n.set_value("nodaemon-keep", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "2-contestant run persisted", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).fan_out_runs.first().is_some_and(|r| r.contestants.len() == 2)
            })
        });
        let (run_id, winner, sibling) = view.read_with(cx, |app, cx| {
            let run = &app.core.read(cx).fan_out_runs[0];
            (
                run.id.clone(),
                run.contestants[0].worktree_path.clone(),
                run.contestants[1].worktree_path.clone(),
            )
        });

        // 1) Simulate reopening the persisted run in a live app with no herdr-core
        //    connection (TEMPEST_NO_DAEMON=1 or failed core connect): Keep must
        //    refuse destructive cleanup and leave the sibling intact.
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.host = None;
                core.live = true;
            });
            app.open_fan_out_view(Some(run_id.clone()), window, cx);
            app.keep_contestant(run_id.clone(), winner.clone(), window, cx);
        });
        view.read_with(cx, |app, _| {
            assert!(app.dialog.is_none(), "no destructive Archive dialog may open without core");
            assert!(
                app.notice.as_deref().is_some_and(|n| n.contains("herdr-core")),
                "notice should explain herdr-core is required: {:?}",
                app.notice
            );
        });
        assert!(Path::new(&sibling).exists(), "sibling must survive in live no-daemon mode");

        // 2) Even if a Keep Archive dialog was already open and the core connection
        //    is gone by Submit time, Submit / Phase 1–2 must refuse deletion too.
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| core.live = false);
            app.keep_contestant(run_id.clone(), winner.clone(), window, cx);
        });
        eventually(cx, "keep archive dialog opened", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState {
                        dialog: Dialog::Archive {
                            branch: ArchiveBranchState::Ready(_),
                            from_keep: true,
                            ..
                        },
                        ..
                    })
                )
            })
        });
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.host = None;
                core.live = true;
            });
            app.submit_dialog(window, cx);
        });
        view.read_with(cx, |app, _| {
            assert!(
                app.dialog
                    .as_ref()
                    .and_then(|s| s.error.as_deref())
                    .is_some_and(|e| e.contains("herdr-core")),
                "Submit without herdr-core must fail closed: {:?}",
                app.dialog.as_ref().and_then(|s| s.error.as_deref())
            );
        });
        assert!(Path::new(&sibling).exists(), "sibling must survive when core is disconnected");
    }

    #[test]
    fn session_host_open_respects_worktree_archive_lock_and_missing_dir() {
        use std::collections::BTreeMap;
        use std::time::{Duration, Instant};
        use tempest_control::service::{Caller, Control};
        use tempest_core::config::Paths;
        use tempest_hc::{HcClient, find_hc_for_test};
        use tempest_term::hosted::{OpenSpec, SessionHost};
        use tempest_term::{TermSize, TerminalEvent};

        let Some(hc_bin) = find_hc_for_test() else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let root = tempfile::Builder::new().prefix("tapp-hc").tempdir_in("/tmp").unwrap();
        let session_name = format!("app-keep-lock-{}", std::process::id());
        // Stops the core however the test ends.
        let _core = tempest_hc::ScratchCore::watch(&hc_bin, &session_name, root.path());
        let started = std::process::Command::new(&hc_bin)
            .args(["server", "start"])
            .env("HC_SESSION", &session_name)
            .env("XDG_STATE_HOME", root.path())
            .env_remove("XDG_RUNTIME_DIR")
            .env("HC_SOCKET", tempest_hc::scratch_socket(root.path(), &session_name))
            .output()
            .unwrap();
        assert!(started.status.success(), "hc server start failed");
        let socket =
            root.path().join("herdr-core").join(&session_name).join(format!("{session_name}.sock"));
        let deadline = Instant::now() + Duration::from_secs(10);
        let client = loop {
            match HcClient::connect_socket(&socket) {
                Ok(c) => break c,
                Err(err) => assert!(Instant::now() < deadline, "hc connect failed: {err}"),
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let host = SessionHost::from_client(client.clone());

        let data = root.path().join("data");
        let wt_dir = root.path().join("wt-keep");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&wt_dir).unwrap();
        let paths = Paths::new(&data);
        let wt_path = wt_dir.canonicalize().unwrap().to_string_lossy().into_owned();
        let control = Control::new(client.clone(), paths.clone(), Caller::default());

        let make_spec = |term_id: &str, target_wt: &str| OpenSpec {
            terminal_id: term_id.to_owned(),
            command: vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()],
            cwd: Some(target_wt.to_owned()),
            env: BTreeMap::new(),
            worktree: target_wt.to_owned(),
            kind: "claude".into(),
            labels: BTreeMap::new(),
            machine: None,
            restored: None,
            attach_only: false,
            expected_machine_id: None,
            expected_machine_target: None,
            launch_guard: None,
            pre_launch_lock: Some(crate::app_view::local_worktree_launch_lock(
                paths.clone(),
                target_wt.to_owned(),
            )),
        };

        // 1. Hold Keep's exclusive archive lock: `SessionHost::open` MUST fail
        //    closed without registering any live terminal in herdr-core.
        let archive_lock =
            tempest_core::fan_out::acquire_worktree_archive_lock(&paths, &wt_path).unwrap();
        let (_term_blocked, mut events_blocked) =
            host.open(make_spec("gui-blocked-1", &wt_path), TermSize::new(80, 24));
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut spawn_err = None;
        while Instant::now() < deadline {
            if let Ok(ev) = events_blocked.try_recv()
                && let TerminalEvent::SpawnFailed(msg) = ev
            {
                spawn_err = Some(msg);
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            spawn_err.as_deref().is_some_and(|m| m.contains("currently being deleted")),
            "SessionHost::open must fail with archive-lock message, got: {spawn_err:?}"
        );
        assert!(
            !control.has_live_local_agent_in_worktree(&wt_path).unwrap(),
            "no live local agent may be registered while archive lock is held"
        );

        // 2. Release archive lock: `SessionHost::open` now succeeds and the new
        //    local agent is immediately visible to `has_live_local_agent_in_worktree`.
        drop(archive_lock);
        let (_term_ok, _events_ok) =
            host.open(make_spec("gui-allowed-2", &wt_path), TermSize::new(80, 24));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !control.has_live_local_agent_in_worktree(&wt_path).unwrap()
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            control.has_live_local_agent_in_worktree(&wt_path).unwrap(),
            "GUI SessionHost::open terminal must be observed once archive lock is released"
        );

        // 3. If the worktree directory was deleted right before `SessionHost::open`
        //    acquired the shared launch lock, launch is refused cleanly too.
        let gone_dir = root.path().join("wt-gone");
        std::fs::create_dir_all(&gone_dir).unwrap();
        let gone_path = gone_dir.canonicalize().unwrap().to_string_lossy().into_owned();
        std::fs::remove_dir_all(&gone_dir).unwrap();
        let (_term_gone, mut events_gone) =
            host.open(make_spec("gui-gone-3", &gone_path), TermSize::new(80, 24));
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut gone_err = None;
        while Instant::now() < deadline {
            if let Ok(ev) = events_gone.try_recv()
                && let TerminalEvent::SpawnFailed(msg) = ev
            {
                gone_err = Some(msg);
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            gone_err.as_deref().is_some_and(|m| m.contains("no longer exists")),
            "SessionHost::open on deleted worktree must refuse cleanly, got: {gone_err:?}"
        );
        assert!(!control.has_live_local_agent_in_worktree(&gone_path).unwrap());

        for t in client
            .list_all(&BTreeMap::from([(tempest_hc::labels::OWNER.to_owned(), "1".to_owned())]))
            .unwrap_or_default()
        {
            let _ = client.kill(&t.address);
        }
        let _ = client.stop_server();
    }

    #[gpui_kit::test]
    fn fan_out_multi_window_one_owner_routing_and_detached_dirty_editor_guard(
        cx: &mut TestAppContext,
    ) {
        use tempest_core::pane::EditorType;

        let (scratch, win1, cx) = app_on_repo(cx);
        let worktrees_root = scratch.config.join("wt-root");
        let (core, manager) = win1.read_with(cx, |app, cx| {
            (app.core.clone(), app.core.read(cx).manager.clone().unwrap())
        });
        {
            let mut mgr = manager.lock();
            let mut cfg = mgr.config().clone();
            cfg.worktree_root = worktrees_root.to_string_lossy().into_owned();
            mgr.save_config(cfg).unwrap();
        }
        win1.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.worktree_root = worktrees_root.to_string_lossy().into_owned();
            });
        });

        // Start a 2-contestant run from Window 1.
        win1.update_in(cx, |app, window, cx| {
            app.run_command("fan-out.start", window, cx);
            if let Some(DialogState { dialog: Dialog::FanOut { prompt, name, .. }, .. }) =
                &app.dialog
            {
                prompt.update(cx, |p, cx| p.set_value("Multi-window test", window, cx));
                name.update(cx, |n, cx| n.set_value("mw-fan-out", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "run created", |cx| {
            win1.read_with(cx, |app, cx| {
                app.core.read(cx).fan_out_runs.first().is_some_and(|r| r.contestants.len() == 2)
            })
        });
        let (run_id, wt0, wt1) = win1.read_with(cx, |app, cx| {
            let run = &app.core.read(cx).fan_out_runs[0];
            (
                run.id.clone(),
                run.contestants[0].worktree_path.clone(),
                run.contestants[1].worktree_path.clone(),
            )
        });

        // Window 1 selects contestant 0 (`wt0`) and leaves Compare closed.
        win1.update_in(cx, |app, window, cx| app.select_worktree(&wt0, window, cx));
        assert!(win1.read_with(cx, |app, _| app.fan_out_view.is_none()));

        // Open a second window via `window.new` and open Compare Agent Runs independently there.
        win1.update_in(cx, |app, window, cx| app.run_command("window.new", window, cx));
        eventually(cx, "second window opened", |cx| {
            core.read_with(cx, |c, _| c.windows.len() == 2)
        });
        let (handle2, win2) = core.read_with(cx, |c, _| {
            let w = &c.windows[1];
            (w.handle, w.view.upgrade().unwrap())
        });
        cx.update(|_, cx| {
            let _ = handle2.update(cx, |_, window, cx| {
                win2.update(cx, |app, cx| {
                    app.select_worktree(&scratch.worktree, window, cx);
                    app.open_fan_out_view(Some(run_id.clone()), window, cx);
                });
            });
        });
        assert!(win1.read_with(cx, |app, _| app.fan_out_view.is_none()));
        assert!(win2.read_with(cx, |app, cx| {
            app.fan_out_view
                .as_ref()
                .is_some_and(|v| v.read(cx).selected_run_id() == Some(run_id.as_str()))
        }));

        // Clicking "Open Diff" for `wt0` from Window 2 must respect one-owner:
        // Window 1 (which owns `wt0`) enters VCS mode, while Window 2 keeps its own worktree!
        cx.update(|_, cx| {
            let _ = handle2.update(cx, |_, window, cx| {
                win2.update(cx, |app, cx| app.open_contestant_diff(&wt0, window, cx));
            });
        });
        cx.run_until_parked();
        assert!(win1.read_with(cx, |app, _| {
            app.selected.as_deref() == Some(wt0.as_str()) && app.vcs_mode.contains(&wt0)
        }));
        assert_eq!(
            win2.read_with(cx, |app, _| app.selected.clone()),
            Some(scratch.worktree.clone())
        );

        // Open a built-in editor in `wt1`, dirty it, and pop it into a detached window.
        let file_path = Path::new(&wt1).join("notes.txt").to_string_lossy().into_owned();
        win1.update_in(cx, |app, window, cx| {
            app.select_worktree(&wt1, window, cx);
            app.open_file(&file_path, None, Some(EditorType::BuiltIn), window, cx);
        });
        let (pane_id, tab_id) = win1.read_with(cx, |app, cx| {
            let tree = &app.core.read(cx).trees[&wt1];
            tree.all_panes()
                .into_iter()
                .find_map(|p| {
                    p.tabs
                        .iter()
                        .find(|t| t.editor_file_path.as_deref() == Some(file_path.as_str()))
                        .map(|t| (p.id.clone(), t.id.clone()))
                })
                .unwrap()
        });
        eventually(cx, "editor loaded", |cx| {
            win1.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .editors
                    .get(&tab_id)
                    .is_some_and(|ed| !ed.read(cx).text(cx).is_empty())
            })
        });
        let editor =
            win1.read_with(cx, |app, cx| app.core.read(cx).editors.get(&tab_id).unwrap().clone());
        editor.update_in(cx, |ed, window, cx| {
            ed.set_text_for_test("detached dirty edit\n", window, cx);
        });
        assert!(editor.read_with(cx, |ed, _| ed.is_dirty()));

        // Pop the dirty editor tab out into a detached window, and move Window 1 back to `wt0`.
        win1.update(cx, |app, cx| {
            app.move_tab_to_new_window(&pane_id, &tab_id, None, cx);
        });
        eventually(cx, "detached window registered", |cx| {
            core.read_with(cx, |c, _| c.windows.iter().any(|w| w.detached))
        });
        win1.update_in(cx, |app, window, cx| app.select_worktree(&wt0, window, cx));
        // Clear any local agent terminal that started when the editor popped out
        // so Keep is blocked strictly by the detached dirty editor, not a live agent.
        core.update(cx, |c, _| {
            c.terminals.clear();
            c.hosted.clear();
        });
        assert!(core.read_with(cx, |c, cx| {
            !c.trees[&wt1]
                .all_panes()
                .into_iter()
                .flat_map(|p| p.tabs.iter())
                .any(|t| t.id == tab_id)
                && c.has_unsaved_editors_in_worktree(&wt1, cx)
        }));

        // Now trigger Keep on `wt0` from Window 2: `wt1` MUST be blocked because
        // its dirty editor lives in the detached window!
        cx.update(|_, cx| {
            let _ = handle2.update(cx, |_, window, cx| {
                win2.update(cx, |app, cx| {
                    app.keep_contestant(run_id.clone(), wt0.clone(), window, cx);
                });
            });
        });
        eventually(cx, "detached dirty editor blocked Keep", |cx| {
            win2.read_with(cx, |app, _| {
                app.notice.as_deref().is_some_and(|n| n.contains("unsaved editor"))
            })
        });
        assert!(win2.read_with(cx, |app, _| app.dialog.is_none()));
        assert!(Path::new(&wt1).exists());
        assert!(editor.read_with(cx, |ed, _| ed.is_dirty()));
    }

    #[gpui_kit::test]
    fn fan_out_keep_two_window_winner_switch_and_phase2_detached_edit_guard(
        cx: &mut TestAppContext,
    ) {
        use tempest_core::pane::EditorType;

        let (scratch, win1, cx) = app_on_repo(cx);
        let worktrees_root = scratch.config.join("wt-root");
        let (core, manager) = win1.read_with(cx, |app, cx| {
            (app.core.clone(), app.core.read(cx).manager.clone().unwrap())
        });
        {
            let mut mgr = manager.lock();
            let mut cfg = mgr.config().clone();
            cfg.worktree_root = worktrees_root.to_string_lossy().into_owned();
            mgr.save_config(cfg).unwrap();
        }
        win1.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.worktree_root = worktrees_root.to_string_lossy().into_owned();
            });
        });

        // Start a 2-contestant run.
        win1.update_in(cx, |app, window, cx| {
            app.run_command("fan-out.start", window, cx);
            if let Some(DialogState { dialog: Dialog::FanOut { prompt, name, .. }, .. }) =
                &app.dialog
            {
                prompt.update(cx, |p, cx| p.set_value("Two-window Keep race", window, cx));
                name.update(cx, |n, cx| n.set_value("mw-keep-race", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "run created", |cx| {
            win1.read_with(cx, |app, cx| {
                app.core.read(cx).fan_out_runs.first().is_some_and(|r| r.contestants.len() == 2)
            })
        });
        let (run_id, wt_a, wt_b) = win1.read_with(cx, |app, cx| {
            let run = &app.core.read(cx).fan_out_runs[0];
            (
                run.id.clone(),
                run.contestants[0].worktree_path.clone(),
                run.contestants[1].worktree_path.clone(),
            )
        });

        // Open a second window and open Compare Agent Runs in BOTH windows.
        // Clear any local agent PTYs that spawned on the newly opened window so
        // Keep tests winner-switch / Phase-2 edit guards deterministically even
        // when `claude`/`codex` exist in PATH.
        win1.update_in(cx, |app, window, cx| app.run_command("window.new", window, cx));
        eventually(cx, "second window opened", |cx| {
            core.read_with(cx, |c, _| c.windows.len() == 2)
        });
        let (handle2, win2) = core.read_with(cx, |c, _| {
            let w = &c.windows[1];
            (w.handle, w.view.upgrade().unwrap())
        });
        cx.update(|_, cx| {
            let _ = handle2.update(cx, |_, window, cx| {
                win2.update(cx, |app, cx| {
                    app.open_fan_out_view(Some(run_id.clone()), window, cx);
                });
            });
        });
        core.update(cx, |c, _| {
            c.terminals.clear();
            c.hosted.clear();
        });

        // 1) Finding #1: Window 1 clicks Keep A -> Delete B dialog opens and stays open.
        win1.update_in(cx, |app, window, cx| {
            app.keep_contestant(run_id.clone(), wt_a.clone(), window, cx);
        });
        eventually(cx, "win1 Delete B dialog ready", |cx| {
            win1.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState {
                        dialog: Dialog::Archive {
                            worktree,
                            branch: ArchiveBranchState::Ready(_),
                            from_keep: true,
                            ..
                        },
                        ..
                    }) if worktree.path == wt_b
                )
            })
        });

        // Window 2 now clicks Keep B -> B becomes the recorded winner!
        cx.update(|_, cx| {
            let _ = handle2.update(cx, |_, window, cx| {
                win2.update(cx, |app, cx| {
                    app.keep_contestant(run_id.clone(), wt_b.clone(), window, cx);
                });
            });
        });
        eventually(cx, "win2 Keep B recorded and Delete A dialog ready", |cx| {
            win2.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState {
                        dialog: Dialog::Archive {
                            worktree,
                            branch: ArchiveBranchState::Ready(_),
                            from_keep: true,
                            ..
                        },
                        ..
                    }) if worktree.path == wt_a
                )
            })
        });

        // Submitting Window 1's STALE Delete B dialog MUST be refused so winner B survives!
        win1.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        win1.read_with(cx, |app, _| {
            let err = app.dialog.as_ref().and_then(|s| s.error.as_deref()).unwrap_or("");
            assert!(
                err.contains("no longer current"),
                "stale Keep dialog must fail closed, got: {err:?}"
            );
        });
        assert!(Path::new(&wt_b).exists(), "newly designated winner B must NOT be deleted");
        let reloaded = FanOutStore::load(&tempest_core::config::Paths::new(&scratch.config));
        assert_eq!(
            reloaded.find(&run_id).unwrap().kept_worktree_path.as_deref(),
            Some(wt_b.as_str())
        );

        // Close stale dialogs before testing Phase 2 detached edit guard.
        win1.update_in(cx, |app, window, cx| app.close_dialog(window, cx));
        cx.update(|_, cx| {
            let _ = handle2.update(cx, |_, window, cx| {
                win2.update(cx, |app, cx| app.close_dialog(window, cx));
            });
        });

        // 2) Finding #2: Reproduce the exact dirty-confirmed (`allow_dirty = true`)
        //    edit+save race during Phase 2:
        //    - Give `wt_a` an existing uncommitted file (`wip.txt`) so Keep requires
        //      and receives `dirty_confirmed = true` (`allow_dirty = true`).
        //    - Open a CLEAN detached editor on `notes.txt` in `wt_a`.
        //    - Pause Phase 2 via async oneshot gate, perform a REAL edit + disk save
        //      on `notes.txt` (clearing `dirty_atom` back to `false`!), then resume
        //      Phase 2: Phase 2 MUST detect the bumped `change_epoch` and abort before
        //      touching disk, preserving both `wt_a` and the newly saved `notes.txt`!
        std::fs::write(Path::new(&wt_a).join("wip.txt"), "existing uncommitted work\n").unwrap();
        cx.update(|_, cx| {
            let _ = handle2.update(cx, |_, window, cx| {
                win2.update(cx, |app, cx| {
                    app.select_worktree(&wt_b, window, cx);
                    app.open_fan_out_view(Some(run_id.clone()), window, cx);
                });
            });
        });
        core.update(cx, |c, _| {
            c.terminals.clear();
            c.hosted.clear();
            c.launching.clear();
            c.prepared.clear();
            let shell = tempest_core::pane::PaneTab::new(
                tempest_core::types::PaneTabKind::Shell,
                "Shell".to_owned(),
            );
            c.trees.insert(
                wt_a.clone(),
                tempest_core::pane::PaneNode::Leaf(tempest_core::pane::Pane::new(Some(shell))),
            );
        });
        let file_path = Path::new(&wt_a).join("notes.txt").to_string_lossy().into_owned();
        win1.update_in(cx, |app, window, cx| {
            app.select_worktree(&wt_a, window, cx);
            app.open_file(&file_path, None, Some(EditorType::BuiltIn), window, cx);
        });
        let (pane_id, tab_id) = win1.read_with(cx, |app, cx| {
            let tree = &app.core.read(cx).trees[&wt_a];
            tree.all_panes()
                .into_iter()
                .find_map(|p| {
                    p.tabs
                        .iter()
                        .find(|t| t.editor_file_path.as_deref() == Some(file_path.as_str()))
                        .map(|t| (p.id.clone(), t.id.clone()))
                })
                .unwrap()
        });
        eventually(cx, "clean editor loaded", |cx| {
            win1.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .editors
                    .get(&tab_id)
                    .is_some_and(|ed| !ed.read(cx).text(cx).is_empty())
            })
        });
        let editor =
            win1.read_with(cx, |app, cx| app.core.read(cx).editors.get(&tab_id).unwrap().clone());
        assert!(!editor.read_with(cx, |ed, _| ed.is_dirty()));
        win1.update(cx, |app, cx| app.move_tab_to_new_window(&pane_id, &tab_id, None, cx));
        eventually(cx, "detached editor window opened", |cx| {
            core.read_with(cx, |c, _| c.windows.iter().any(|w| w.detached))
        });
        let detached_handle =
            core.read_with(cx, |c, _| c.windows.iter().find(|w| w.detached).unwrap().handle);
        win1.update_in(cx, |app, window, cx| app.select_worktree(&wt_b, window, cx));
        core.update(cx, |c, _| {
            c.terminals.clear();
            c.hosted.clear();
        });

        // Window 2 runs Keep B -> Delete A dialog opens with `dirty_warning: Some`
        // (for `wip.txt`), while A's detached `notes.txt` editor is CLEAN.
        cx.update(|_, cx| {
            let _ = handle2.update(cx, |_, window, cx| {
                win2.update(cx, |app, cx| {
                    app.keep_contestant(run_id.clone(), wt_b.clone(), window, cx);
                });
            });
        });
        eventually(cx, "Delete A dirty-confirmed dialog ready", |cx| {
            win2.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState {
                        dialog: Dialog::Archive {
                            worktree,
                            branch: ArchiveBranchState::Ready(_),
                            from_keep: true,
                            dirty_warning: Some(_),
                            ..
                        },
                        ..
                    }) if worktree.path == wt_a
                )
            })
        });

        // Install an async oneshot gate so Phase 2 pauses right before its checks
        // while the UI thread remains free to perform a real edit AND real save!
        let (entered_tx, mut entered_rx) = futures::channel::oneshot::channel::<()>();
        let (release_tx, release_rx) = futures::channel::oneshot::channel::<()>();
        core.update(cx, |c, _| {
            c.keep_phase2_gate = Some((entered_tx, release_rx));
        });

        // Confirm dirty deletion (`allow_dirty = true`) and submit.
        cx.update(|_, cx| {
            let _ = handle2.update(cx, |_, window, cx| {
                win2.update(cx, |app, cx| {
                    if let Some(DialogState {
                        dialog: Dialog::Archive { dirty_confirmed, .. },
                        ..
                    }) = &mut app.dialog
                    {
                        *dirty_confirmed = true;
                    }
                    app.submit_dialog(window, cx);
                });
            });
        });
        eventually(cx, "Phase 2 paused at async gate", |_| {
            matches!(entered_rx.try_recv(), Ok(Some(())))
        });

        // Perform a REAL edit AND REAL disk save in the detached editor while Phase 2
        // is pending! The save clears `dirty_atom` back to `false`, leaving only the
        // incremented `change_epoch` to prove new work arrived.
        let saved_text = "edited and saved during phase 2!\n";
        cx.update(|_, cx| {
            let _ = detached_handle.update(cx, |_, window, cx| {
                editor.update(cx, |ed, cx| {
                    ed.set_text_for_test(saved_text, window, cx);
                    assert!(ed.is_dirty());
                    ed.save(window, cx).detach();
                });
            });
        });
        eventually(cx, "detached editor save completed on disk", |cx| {
            !editor.read_with(cx, |ed, _| ed.is_dirty())
                && std::fs::read_to_string(&file_path).ok().as_deref() == Some(saved_text)
        });
        assert!(!editor.read_with(cx, |ed, _| ed.is_dirty()), "save cleared dirty flag");

        // Resume Phase 2 -> MUST see the bumped `change_epoch` and abort before removal!
        let _ = release_tx.send(());
        eventually(cx, "Phase 2 aborted due to late detached edit+save", |cx| {
            win2.read_with(cx, |app, _| {
                app.dialog.as_ref().is_some_and(|s| {
                    !s.busy && s.error.as_deref().is_some_and(|e| e.contains("modified or saved"))
                })
            })
        });
        assert!(
            Path::new(&wt_a).exists(),
            "worktree A must NOT be deleted after Phase 2 edit+save"
        );
        assert_eq!(
            std::fs::read_to_string(&file_path).unwrap(),
            saved_text,
            "newly saved file content must remain intact on disk"
        );
        assert!(
            core.read_with(cx, |c, _| c.windows.iter().any(|w| w.detached)),
            "detached editor window must remain open when Phase 2 aborts"
        );
        assert!(
            core.read_with(cx, |c, _| !c.keep_deleting_worktrees.contains(&wt_a)),
            "keep_deleting_worktrees cleared after Phase 2 failure"
        );
    }

    #[gpui_kit::test]
    fn fan_out_detached_agent_go_to_agent_and_archive_when_all_worktrees_owned(
        cx: &mut TestAppContext,
    ) {
        let (scratch, win1, cx) = app_on_repo(cx);
        let worktrees_root = scratch.config.join("wt-root");
        let (core, manager) = win1.read_with(cx, |app, cx| {
            (app.core.clone(), app.core.read(cx).manager.clone().unwrap())
        });
        {
            let mut mgr = manager.lock();
            let mut cfg = mgr.config().clone();
            cfg.worktree_root = worktrees_root.to_string_lossy().into_owned();
            mgr.save_config(cfg).unwrap();
        }
        win1.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.worktree_root = worktrees_root.to_string_lossy().into_owned();
            });
        });

        // Start a 2-contestant run.
        win1.update_in(cx, |app, window, cx| {
            app.run_command("fan-out.start", window, cx);
            if let Some(DialogState { dialog: Dialog::FanOut { prompt, name, .. }, .. }) =
                &app.dialog
            {
                prompt.update(cx, |p, cx| p.set_value("Detached Go-to-Agent test", window, cx));
                name.update(cx, |n, cx| n.set_value("mw-detached-agent", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "run created", |cx| {
            win1.read_with(cx, |app, cx| {
                app.core.read(cx).fan_out_runs.first().is_some_and(|r| r.contestants.len() == 2)
            })
        });
        let (run_id, wt0, wt1, agent0) = win1.read_with(cx, |app, cx| {
            let run = &app.core.read(cx).fan_out_runs[0];
            (
                run.id.clone(),
                run.contestants[0].worktree_path.clone(),
                run.contestants[1].worktree_path.clone(),
                run.contestants[0].agent_id.clone().unwrap(),
            )
        });

        // 1) Finding #3: Pop contestant 0's agent tab into a detached window,
        //    open Compare in THAT detached window, and invoke Go to Agent:
        //    must stay detached in that same window without folding into primary!
        win1.update_in(cx, |app, window, cx| {
            app.select_worktree(&wt0, window, cx);
            app.open_tab_of_kind(tempest_core::types::PaneTabKind::Shell, false, false, window, cx);
        });
        let (agent_pane_id, agent_tab_id) = win1.read_with(cx, |app, cx| {
            let tree = &app.core.read(cx).trees[&wt0];
            tree.all_panes()
                .into_iter()
                .find_map(|p| {
                    p.tabs
                        .iter()
                        .find(|t| t.terminal_id.as_deref() == Some(agent0.as_str()))
                        .map(|t| (p.id.clone(), t.id.clone()))
                })
                .unwrap()
        });
        win1.update(cx, |app, cx| {
            app.move_tab_to_new_window(&agent_pane_id, &agent_tab_id, None, cx);
        });
        eventually(cx, "detached agent window opened", |cx| {
            core.read_with(cx, |c, _| c.windows.iter().any(|w| w.detached))
        });
        let (det_handle, det_view) = core.read_with(cx, |c, _| {
            let w = c.windows.iter().find(|w| w.detached).unwrap();
            (w.handle, w.view.upgrade().unwrap())
        });
        cx.update(|_, cx| {
            let _ = det_handle.update(cx, |_, window, cx| {
                det_view.update(cx, |app, cx| {
                    app.open_fan_out_view(Some(run_id.clone()), window, cx);
                    app.go_to_contestant_agent(&wt0, Some(agent0.clone()), window, cx);
                });
            });
        });
        cx.run_until_parked();
        assert!(det_view.read_with(cx, |app, cx| {
            app.detached
                && app.fan_out_view.is_none()
                && app
                    .current_pane(cx)
                    .and_then(|p| p.selected_tab())
                    .and_then(|t| t.terminal_id.as_deref())
                    == Some(agent0.as_str())
        }));

        // Close the detached window before testing Finding #5.
        let det_id = det_view.read_with(cx, |app, _| app.window_id.clone());
        core.update(cx, |c, cx| c.unregister_window(&det_id, cx));
        cx.update(|_, cx| {
            let _ = det_handle.update(cx, |_, window, _| window.remove_window());
        });
        drop(det_view);
        eventually(cx, "detached window closed", |cx| {
            core.read_with(cx, |c, _| c.windows.len() == 1)
        });

        // 2) Finding #5: Have EVERY remaining worktree owned by a primary window:
        //    win1 owns `scratch.worktree`, win2 owns `wt0`, win3 owns `wt1`.
        //    Archive `wt1` from win3 (with Compare open): no unowned replacement
        //    exists, so win3 must become unassigned (`selected == None` AND
        //    `WindowRecord.worktree == None`) while keeping Compare open!
        win1.update_in(cx, |app, window, cx| app.select_worktree(&scratch.worktree, window, cx));
        win1.update_in(cx, |app, window, cx| app.run_command("window.new", window, cx));
        eventually(cx, "win2 opened", |cx| core.read_with(cx, |c, _| c.windows.len() == 2));
        win1.update_in(cx, |app, window, cx| app.run_command("window.new", window, cx));
        eventually(cx, "win3 opened", |cx| core.read_with(cx, |c, _| c.windows.len() == 3));
        let (h2, w2, h3, w3, w3_id) = core.read_with(cx, |c, _| {
            let r2 = &c.windows[1];
            let r3 = &c.windows[2];
            (
                r2.handle,
                r2.view.upgrade().unwrap(),
                r3.handle,
                r3.view.upgrade().unwrap(),
                r3.id.clone(),
            )
        });
        cx.update(|_, cx| {
            let _ = h2.update(cx, |_, window, cx| {
                w2.update(cx, |app, cx| app.select_worktree(&wt0, window, cx));
            });
            let _ = h3.update(cx, |_, window, cx| {
                w3.update(cx, |app, cx| {
                    app.select_worktree(&wt1, window, cx);
                    app.open_fan_out_view(Some(run_id.clone()), window, cx);
                });
            });
        });
        let wt1_obj = core.read_with(cx, |c, _| {
            c.worktrees.values().flatten().find(|w| w.path == wt1).cloned().unwrap()
        });
        core.update(cx, |c, cx| {
            c.archive_worktree_now(wt1_obj, None, tempest_core::worktree::UnsavedWork::Keep, cx);
        });
        eventually(cx, "wt1 archived and win3 unassigned", |cx| {
            !Path::new(&wt1).exists()
                && w3.read_with(cx, |app, _| app.selected.is_none())
                && core.read_with(cx, |c, _| {
                    c.window_by_id(&w3_id).is_some_and(|r| r.worktree.is_none())
                })
        });
        assert!(w3.read_with(cx, |app, _| app.fan_out_view.is_some()));
    }

    #[gpui_kit::test]
    fn fan_out_keep_phase2_protects_unmaterialized_detached_editor_selected_saved_and_closed(
        cx: &mut TestAppContext,
    ) {
        use tempest_core::pane::{EditorType, Pane, PaneNode, PaneTab};
        use tempest_core::types::PaneTabKind;

        let (scratch, win1, cx) = app_on_repo(cx);
        let worktrees_root = scratch.config.join("wt-root");
        let (core, manager) = win1.read_with(cx, |app, cx| {
            (app.core.clone(), app.core.read(cx).manager.clone().unwrap())
        });
        {
            let mut mgr = manager.lock();
            let mut cfg = mgr.config().clone();
            cfg.worktree_root = worktrees_root.to_string_lossy().into_owned();
            mgr.save_config(cfg).unwrap();
        }
        win1.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.worktree_root = worktrees_root.to_string_lossy().into_owned();
            });
        });

        // Start a 2-contestant run.
        win1.update_in(cx, |app, window, cx| {
            app.run_command("fan-out.start", window, cx);
            if let Some(DialogState { dialog: Dialog::FanOut { prompt, name, .. }, .. }) =
                &app.dialog
            {
                prompt.update(cx, |p, cx| p.set_value("Unmaterialized tab guard", window, cx));
                name.update(cx, |n, cx| n.set_value("mw-unmat-tab", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "run created", |cx| {
            win1.read_with(cx, |app, cx| {
                app.core.read(cx).fan_out_runs.first().is_some_and(|r| r.contestants.len() == 2)
            })
        });
        let (run_id, wt_a, wt_b) = win1.read_with(cx, |app, cx| {
            let run = &app.core.read(cx).fan_out_runs[0];
            (
                run.id.clone(),
                run.contestants[0].worktree_path.clone(),
                run.contestants[1].worktree_path.clone(),
            )
        });

        // Make `wt_a` already dirty on disk so Keep receives `dirty_confirmed = true`.
        std::fs::write(Path::new(&wt_a).join("wip.txt"), "existing dirty file\n").unwrap();
        let file_path = Path::new(&wt_a).join("notes.txt").to_string_lossy().into_owned();

        // Open a detached window owned by `wt_b` (a DIFFERENT worktree!) holding
        // a selected shell tab AND an UNSELECTED, UNMATERIALIZED built-in editor
        // tab whose file path points inside `wt_a` (`wt_a/notes.txt`).
        let shell_tab = PaneTab::new(PaneTabKind::Shell, "Shell".to_owned());
        let mut bg_editor_tab = PaneTab::new(PaneTabKind::Editor, "notes.txt".to_owned());
        bg_editor_tab.editor_file_path = Some(file_path.clone());
        bg_editor_tab.editor_type = Some(EditorType::BuiltIn);
        bg_editor_tab.restored_from_session = true;
        let bg_tab_id = bg_editor_tab.id.clone();
        let mut det_pane = Pane::new(Some(shell_tab));
        let det_pane_id = det_pane.id.clone();
        det_pane.tabs.push(bg_editor_tab);
        let det_tree = PaneNode::Leaf(det_pane);

        core.update(cx, |c, cx| {
            c.terminals.clear();
            c.hosted.clear();
            c.open_new_window(
                super::super::core::WindowInit::detached_with(wt_b.clone(), det_tree),
                None,
                cx,
            );
        });
        eventually(cx, "detached window with unmaterialized tab opened", |cx| {
            core.read_with(cx, |c, _| c.windows.iter().any(|w| w.detached))
        });
        let (det_handle, det_view) = core.read_with(cx, |c, _| {
            let w = c.windows.iter().find(|w| w.detached).unwrap();
            (w.handle, w.view.upgrade().unwrap())
        });
        // Confirm the background editor tab is NOT yet materialized in `core.editors`.
        assert!(core.read_with(cx, |c, _| !c.editors.contains_key(&bg_tab_id)));

        // Trigger Keep on `wt_b` from win1 -> dirty confirmation dialog opens for `wt_a`.
        win1.update_in(cx, |app, window, cx| {
            app.keep_contestant(run_id.clone(), wt_b.clone(), window, cx);
        });
        eventually(cx, "Delete A dirty dialog ready", |cx| {
            win1.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState {
                        dialog: Dialog::Archive {
                            worktree,
                            branch: ArchiveBranchState::Ready(_),
                            from_keep: true,
                            dirty_warning: Some(_),
                            ..
                        },
                        ..
                    }) if worktree.path == wt_a
                )
            })
        });

        // Pause Phase 2 at the async gate, confirm dirty deletion (`allow_dirty = true`), submit.
        let (entered_tx, mut entered_rx) = futures::channel::oneshot::channel::<()>();
        let (release_tx, release_rx) = futures::channel::oneshot::channel::<()>();
        core.update(cx, |c, _| {
            c.keep_phase2_gate = Some((entered_tx, release_rx));
        });
        win1.update_in(cx, |app, window, cx| {
            if let Some(DialogState { dialog: Dialog::Archive { dirty_confirmed, .. }, .. }) =
                &mut app.dialog
            {
                *dirty_confirmed = true;
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "Phase 2 paused at gate", |_| matches!(entered_rx.try_recv(), Ok(Some(()))));

        // NOW select the previously unmaterialized tab in the detached window,
        // wait for it to materialize & load, edit + save it on disk, AND close the tab!
        cx.update(|_, cx| {
            let _ = det_handle.update(cx, |_, window, cx| {
                det_view.update(cx, |app, cx| {
                    app.select_tab(&det_pane_id, &bg_tab_id, window, cx);
                });
            });
        });
        eventually(cx, "unmaterialized tab materialized and loaded during Phase 2", |cx| {
            core.read_with(cx, |c, cx| {
                c.editors.get(&bg_tab_id).is_some_and(|ed| !ed.read(cx).text(cx).is_empty())
            })
        });
        let editor = core.read_with(cx, |c, _| c.editors.get(&bg_tab_id).unwrap().clone());
        let saved_text = "newly materialized, edited, saved, and closed during phase 2!\n";
        cx.update(|_, cx| {
            let _ = det_handle.update(cx, |_, window, cx| {
                editor.update(cx, |ed, cx| {
                    ed.set_text_for_test(saved_text, window, cx);
                    ed.save(window, cx).detach();
                });
            });
        });
        eventually(cx, "saved to disk and dirty cleared", |cx| {
            !editor.read_with(cx, |ed, _| ed.is_dirty())
                && std::fs::read_to_string(&file_path).ok().as_deref() == Some(saved_text)
        });
        // Even closing the tab after saving must NOT erase the worktree-level edit epoch!
        cx.update(|_, cx| {
            let _ = det_handle.update(cx, |_, window, cx| {
                det_view.update(cx, |app, cx| {
                    app.close_tab(&det_pane_id, &bg_tab_id, window, cx);
                });
            });
        });
        cx.run_until_parked();
        assert!(core.read_with(cx, |c, _| !c.editors.contains_key(&bg_tab_id)));

        // Release Phase 2 -> MUST abort via worktree-level `worktree_editor_epochs`!
        let _ = release_tx.send(());
        eventually(cx, "Phase 2 aborted via worktree-level edit epoch", |cx| {
            win1.read_with(cx, |app, _| {
                app.dialog.as_ref().is_some_and(|s| {
                    !s.busy && s.error.as_deref().is_some_and(|e| e.contains("modified or saved"))
                })
            })
        });
        assert!(Path::new(&wt_a).exists(), "worktree A must NOT be deleted");
        assert_eq!(
            std::fs::read_to_string(&file_path).unwrap(),
            saved_text,
            "saved content from newly materialized+closed tab must remain intact on disk"
        );
    }

    #[gpui_kit::test]
    fn fan_out_persists_and_displays_worktree_include_reports_and_missing_file_callout(
        cx: &mut TestAppContext,
    ) {
        use tempest_core::worktree_include::{SkippedEntry, WorktreeIncludeReport};

        use crate::app_view::test_support::git;

        let (scratch, view, cx) = app_on_repo(cx);
        let worktrees_root = scratch.config.join("wt-root");
        let manager = view.read_with(cx, |app, cx| app.core.read(cx).manager.clone().unwrap());
        {
            let mut mgr = manager.lock();
            let mut cfg = mgr.config().clone();
            cfg.worktree_root = worktrees_root.to_string_lossy().into_owned();
            mgr.save_config(cfg).unwrap();
        }
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.worktree_root = worktrees_root.to_string_lossy().into_owned();
            });
        });
        // Set up `.gitignore`, `.worktreeinclude` (with one valid ignored file
        // and one refused traversal pattern), and an ignored `.env` file.
        std::fs::write(scratch.repo.join(".gitignore"), ".env\n").unwrap();
        std::fs::write(scratch.repo.join(".worktreeinclude"), ".env\n../escape.txt\n").unwrap();
        git(&scratch.repo, &["add", ".gitignore", ".worktreeinclude"]);
        git(&scratch.repo, &["commit", "-q", "-m", "add worktreeinclude"]);
        std::fs::write(scratch.repo.join(".env"), "SECRET=1\n").unwrap();

        // Start a 2-contestant fan-out run through the dialog.
        view.update_in(cx, |app, window, cx| app.open_fan_out_dialog(None, window, cx));
        cx.run_until_parked();
        view.update_in(cx, |app, window, cx| {
            if let Some(DialogState { dialog: Dialog::FanOut { prompt, .. }, .. }) = &app.dialog {
                prompt.update(cx, |t, cx| t.set_value("check includes", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "fan-out run saved with worktree_include reports", |cx| {
            view.read_with(cx, |app, cx| {
                let runs = &app.core.read(cx).fan_out_runs;
                runs.len() == 1 && runs[0].contestants.len() == 2 && app.fan_out_view.is_some()
            })
        });

        let saved_run = view.read_with(cx, |app, cx| app.core.read(cx).fan_out_runs[0].clone());
        for c in &saved_run.contestants {
            let report = c
                .worktree_include
                .as_ref()
                .expect("every contestant should keep CreatedWorktree.include_report");
            assert_eq!(report.copied, vec![".env".to_owned()]);
            assert!(
                report.skipped.iter().any(|s| s.path.contains("../escape.txt")),
                "refused pattern should be recorded in skipped: {:?}",
                report.skipped
            );
        }
        assert!(saved_run.include_discrepancies().is_empty());

        // Agent Runs view renders the include report on both cards, with no
        // missing-file warning when both contestants got the same files.
        cx.run_until_parked();
        assert!(cx.debug_bounds("fan-out-include-0").is_some());
        assert!(cx.debug_bounds("fan-out-include-1").is_some());
        assert!(cx.debug_bounds("fan-out-include-missing-0").is_none());
        assert!(cx.debug_bounds("fan-out-include-missing-1").is_none());

        // Inject a run where contestant 1 skipped `.env.local` because the
        // destination already existed: verify the discrepancy records the
        // reason and renders the callout in Agent Runs without claiming missing.
        let mut uneven = saved_run.clone();
        uneven.contestants[0].worktree_include = Some(WorktreeIncludeReport {
            copied: vec![".env".into(), ".env.local".into()],
            skipped: Vec::new(),
            skipped_overflow: 0,
            limit_reached: None,
        });
        uneven.contestants[1].worktree_include = Some(WorktreeIncludeReport {
            copied: vec![".env".into()],
            skipped: vec![SkippedEntry {
                path: ".env.local".into(),
                reason: tempest_core::worktree_include::SKIP_REASON_ALREADY_EXISTS.into(),
            }],
            skipped_overflow: 0,
            limit_reached: None,
        });
        let disc = uneven.include_discrepancies();
        assert_eq!(disc.len(), 1);
        assert_eq!(disc[0].not_copied[0].path, ".env.local");
        assert_eq!(
            disc[0].not_copied[0].reason.as_deref(),
            Some(tempest_core::worktree_include::SKIP_REASON_ALREADY_EXISTS)
        );
        view.update_in(cx, |app, _window, cx| {
            app.core.update(cx, |core, _| {
                core.fan_out_runs = vec![uneven];
            });
            app.sync_fan_out_view(cx);
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("fan-out-include-missing-0").is_none());
        assert!(cx.debug_bounds("fan-out-include-missing-1").is_some());
    }
}

#[cfg(test)]
mod archive_tests {
    use std::path::Path;
    use std::time::Duration;

    use gpui_kit::{Entity, TestAppContext, VisualTestContext};
    use serde_json::json;
    use tempest_control::service::HostContext;
    use tempest_core::pane::PaneTab;
    use tempest_core::types::{PaneTabKind, ScriptOutputBehavior};
    use tempest_hc::{HcClient, HcEvent, RunParams};
    use tempest_term::hosted::SessionHost;

    use super::super::AppView;
    use super::super::test_support::{
        Scratch, add_second_worktree, app_on_repo, eventually, git, set_archive_script,
    };
    use super::*;
    use crate::host_fs::test_support::ScratchHost;
    use crate::palette::ScriptChoice;

    /// Reports a status as an agent's hooks do, then waits.
    fn agent_that_is(state: &str) -> Vec<String> {
        let script = format!("printf '\\033]7501;state={state}:app=claude\\033\\\\'; sleep 600");
        ["/bin/sh", "-c", &script].map(str::to_owned).to_vec()
    }

    /// Start a terminal of Tempest's in a worktree, and return its address.
    fn terminal(
        client: &HcClient,
        id: &str,
        kind: &str,
        worktree: &str,
        argv: Vec<String>,
    ) -> String {
        let label = format!("The {id}");
        let labels = [
            (labels::OWNER, "1"),
            (labels::TERMINAL, id),
            (labels::KIND, kind),
            (labels::WORKTREE, worktree),
            (labels::LABEL, &label),
        ];
        let labels = labels.map(|(name, value)| (name.to_owned(), value.to_owned()));
        let started = client.run(RunParams {
            argv,
            cwd: Some(worktree.to_owned()),
            labels: labels.into(),
            cols: 80,
            rows: 24,
            ..Default::default()
        });
        started.unwrap().address
    }

    /// The app connected to a scratch herdr-core.
    fn connect(host: &ScratchHost, view: &Entity<AppView>, cx: &mut VisualTestContext) {
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host = Some(SessionHost::from_client(host.client.clone()));
            });
        });
    }

    /// Tell the app what herdr-core has, as its first listing does.
    fn list(host: &ScratchHost, view: &Entity<AppView>, cx: &mut VisualTestContext) {
        let terminals = host.client.list(&BTreeMap::new()).unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| core.apply_hosted_snapshot(terminals, cx));
        });
    }

    /// Ask as `archive_worktree` does: the label, and the event it raises.
    fn ask(
        host: &ScratchHost,
        address: &str,
        request: ArchiveRequest,
        view: &Entity<AppView>,
        cx: &mut VisualTestContext,
    ) {
        let label = BTreeMap::from([(labels::ARCHIVE.to_owned(), to_label(&request))]);
        host.client.label(address, &label).unwrap();
        raise(address, request, view, cx);
    }

    fn raise(
        address: &str,
        request: ArchiveRequest,
        view: &Entity<AppView>,
        cx: &mut VisualTestContext,
    ) {
        let event = HcEvent {
            seq: 1,
            kind: "labels".to_owned(),
            terminal: Some(address.to_owned()),
            data: json!({ "labels": { labels::ARCHIVE: to_label(&request) } }),
        };
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| core.apply_hosted_event(event, cx));
        });
    }

    /// Read the answer as `archive_worktree` does, which takes it off then.
    fn answer(
        host: &ScratchHost,
        address: &str,
        request: ArchiveRequest,
        cx: &mut VisualTestContext,
    ) -> ArchiveVerdict {
        let verdict = unread_answer(host, address, request, cx);
        take_off_answer(host, address);
        verdict
    }

    fn take_off_answer(host: &ScratchHost, address: &str) {
        let none = BTreeMap::from([(labels::ARCHIVE_ANSWER.to_owned(), String::new())]);
        host.client.label(address, &none).unwrap();
    }

    /// The answer, left on the terminal: whoever asked never got to read it.
    fn unread_answer(
        host: &ScratchHost,
        address: &str,
        request: ArchiveRequest,
        cx: &mut VisualTestContext,
    ) -> ArchiveVerdict {
        let mut found = None;
        eventually(cx, "the app answers", |_| {
            let labels = host.client.get(address).unwrap().labels;
            let answer = labels.get(labels::ARCHIVE_ANSWER);
            found = answer
                .and_then(|label| from_label::<ArchiveAnswer>(label))
                .filter(|answer| answer.id == request.id);
            found.is_some()
        });
        found.unwrap().verdict
    }

    fn listed(view: &Entity<AppView>, path: &str, cx: &mut VisualTestContext) -> bool {
        view.read_with(cx, |app, cx| {
            app.core.read(cx).worktrees.values().flatten().any(|worktree| worktree.path == path)
        })
    }

    fn live(host: &ScratchHost, address: &str) -> bool {
        host.client.get(address).is_ok_and(|terminal| terminal.is_live())
    }

    fn branch_exists(scratch: &Scratch, branch: &str) -> bool {
        std::process::Command::new("git")
            .args(["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")])
            .current_dir(&scratch.repo)
            .output()
            .unwrap()
            .status
            .success()
    }

    #[gpui_kit::test]
    fn an_agent_archives_its_worktree_once_what_is_in_the_way_is_confirmed(
        cx: &mut TestAppContext,
    ) {
        let Some(host) = ScratchHost::start("archive-asked") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = add_second_worktree(&scratch, "done-with", &view, cx);
        connect(&host, &view, cx);
        let client = &host.client;
        // The one that asks is working itself, as it is while it asks.
        let asking = terminal(client, "asking", "claude", &worktree, agent_that_is("working"));
        let other = terminal(client, "other", "codex", &worktree, agent_that_is("working"));
        let idle = terminal(client, "idle", "claude", &worktree, agent_that_is("idle"));
        let sleep = ["/bin/sleep", "600"].map(str::to_owned).to_vec();
        let shell = terminal(client, "shell", "shell", &worktree, sleep);
        // Busy, but in another worktree.
        let elsewhere =
            terminal(client, "elsewhere", "claude", &scratch.worktree, agent_that_is("working"));
        eventually(cx, "each agent has said what it is doing", |_| {
            [&asking, &other, &idle, &elsewhere]
                .iter()
                .all(|address| client.get(address).unwrap().status.is_some())
                && client.get(&shell).unwrap().foreground.is_some_and(|it| it.name == "sleep")
        });
        list(&host, &view, cx);
        std::fs::write(Path::new(&worktree).join("notes.txt"), "not committed\n").unwrap();

        // Both are said at once, and nothing has happened: it had not been
        // told of either, so confirming them counted for nothing.
        let first = ArchiveRequest::new(true, true, now_ms());
        ask(&host, &asking, first, &view, cx);
        let ArchiveVerdict::Unconfirmed { busy_tabs, uncommitted_changes, .. } =
            answer(&host, &asking, first, cx)
        else {
            panic!("two tabs are busy");
        };
        assert!(uncommitted_changes);
        assert_eq!(
            busy_tabs,
            [
                BusyTab::new("The other", Some("other".to_owned()), "working"),
                BusyTab::new("The shell", None, "running sleep"),
            ]
        );
        assert!(Path::new(&worktree).exists() && live(&host, &asking) && live(&host, &other));

        // Confirming the busy tabs does not give away the changes.
        let second = ArchiveRequest::new(true, false, now_ms());
        ask(&host, &asking, second, &view, cx);
        assert_eq!(
            answer(&host, &asking, second, cx),
            ArchiveVerdict::Unconfirmed {
                busy_tabs: Vec::new(),
                more_busy_tabs: 0,
                uncommitted_changes: true,
                changes_unknown: None,
                submodule_commits: false,
            }
        );
        assert!(Path::new(&worktree).exists());

        // A tab that got busy since is asked about, and no other.
        let late = terminal(client, "late", "claude", &worktree, agent_that_is("blocked"));
        eventually(cx, "the late one has said it waits", |_| {
            client.get(&late).unwrap().status.is_some()
        });
        let third = ArchiveRequest::new(true, true, now_ms());
        ask(&host, &asking, third, &view, cx);
        let waits = "waiting for the user's answer";
        assert_eq!(
            answer(&host, &asking, third, cx),
            ArchiveVerdict::Unconfirmed {
                busy_tabs: vec![BusyTab::new("The late", Some("late".to_owned()), waits)],
                more_busy_tabs: 0,
                uncommitted_changes: false,
                changes_unknown: None,
                submodule_commits: false,
            }
        );
        assert!(Path::new(&worktree).exists() && live(&host, &late));

        let fourth = ArchiveRequest::new(true, true, now_ms());
        ask(&host, &asking, fourth, &view, cx);
        eventually(cx, "the worktree is archived", |cx| {
            !Path::new(&worktree).exists() && !listed(&view, &worktree, cx)
        });
        // Its terminals end, though none of them had a tab yet.
        eventually(cx, "its terminals end", |_| {
            [&asking, &other, &idle, &shell, &late].iter().all(|address| !live(&host, address))
        });
        assert!(live(&host, &elsewhere), "another worktree's go on");
        assert!(branch_exists(&scratch, "done-with"), "its branch is kept");
    }

    /// A repository on the scratch host `box` with the worktrees `names`, kept
    /// in the app as when its folder is added. Returns the home there.
    fn far_repo(
        host: &ScratchHost,
        scratch: &Scratch,
        names: &[&str],
        view: &Entity<AppView>,
        cx: &mut VisualTestContext,
    ) -> String {
        let home = host.far_home.as_ref().unwrap().path().canonicalize().unwrap();
        let home = home.display().to_string();
        let clone = format!("{home}/app");
        git(&scratch.repo, &["clone", "-q", ".", &clone]);
        for name in names {
            let at = format!("{home}/{name}");
            git(Path::new(&clone), &["worktree", "add", "-q", "-b", name, &at]);
        }
        let machines = host.client.machines().unwrap();
        connect(host, view, cx);
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, cx| {
                core.machines = machines;
                core.machines_answered(cx);
            });
            app.submit_add_host_folder("box".into(), clone, window, cx);
        });
        eventually(cx, "the worktrees there are listed", |cx| {
            names.iter().all(|name| kept_on_host(view, &format!("ssh://box{home}/{name}"), cx))
        });
        home
    }

    fn kept_on_host(view: &Entity<AppView>, path: &str, cx: &mut VisualTestContext) -> bool {
        view.read_with(cx, |app, cx| app.core.read(cx).host_folders.find(path).is_some())
    }

    /// As [`terminal`], on the host.
    fn far_terminal(client: &HcClient, id: &str, folder: &str, argv: Vec<String>) -> String {
        let (worktree, label) = (format!("ssh://box{folder}"), format!("The {id}"));
        let labels = [
            (labels::OWNER, "1"),
            (labels::TERMINAL, id),
            (labels::KIND, "claude"),
            (labels::WORKTREE, &worktree),
            (labels::LABEL, &label),
        ];
        let labels = labels.map(|(name, value)| (name.to_owned(), value.to_owned()));
        let started = client.run(RunParams {
            argv,
            cwd: Some(folder.to_owned()),
            labels: labels.into(),
            cols: 80,
            rows: 24,
            on: Some("box".to_owned()),
            ..Default::default()
        });
        started.unwrap().address
    }

    #[gpui_kit::test]
    fn an_agent_on_a_host_archives_its_worktree_there(cx: &mut TestAppContext) {
        let Some(host) = ScratchHost::start_with_isolated_home("archive-far") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let (scratch, view, cx) = app_on_repo(cx);
        let home = far_repo(&host, &scratch, &["done-with", "other"], &view, cx);
        let (done, other) = (format!("{home}/done-with"), format!("{home}/other"));
        let path = format!("ssh://box{done}");
        let client = &host.client;
        let start = |id: &str, folder: &str, state: &str| {
            far_terminal(client, id, folder, agent_that_is(state))
        };
        let asking = start("asking", &done, "working");
        let helper = start("helper", &done, "working");
        let elsewhere = start("elsewhere", &other, "working");
        let in_main = start("in-main", &format!("{home}/app"), "working");
        // One here with the same ID as one there is another terminal, and does not
        // hide that the one there is busy.
        let same_id =
            terminal(client, "helper", "claude", &scratch.worktree, agent_that_is("idle"));
        eventually(cx, "each agent has said what it is doing", |_| {
            [&asking, &helper, &elsewhere, &in_main, &same_id]
                .iter()
                .all(|address| client.get(address).unwrap().status.is_some())
        });
        list(&host, &view, cx);
        std::fs::write(format!("{done}/notes.txt"), "not committed\n").unwrap();
        let issue = json!({ "source": "github", "number": 1, "title": "", "url": "" });
        let links = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                let link = serde_json::from_value(issue.clone()).unwrap();
                core.issue_links.insert(path.clone(), link);
                core.paths.issue_links_file()
            })
        });
        std::fs::write(&links, json!({ &path: issue }).to_string()).unwrap();

        // The repository's own folder is not deleted, whatever is confirmed.
        let refused = ArchiveRequest::new(true, true, now_ms());
        ask(&host, &in_main, refused, &view, cx);
        let ArchiveVerdict::Refused { reason } = answer(&host, &in_main, refused, cx) else {
            panic!("it is the main checkout");
        };
        assert!(reason.contains("repository's own folder"), "{reason}");

        // Too old by the clock there.
        let old = ArchiveRequest::new(true, true, now_ms() - 90_000);
        ask(&host, &elsewhere, old, &view, cx);

        // Asked as the tool does there, of the host's own herdr-core. The app
        // hears of it from the one here, and answers through that.
        let ask_there = |cx: &mut VisualTestContext| {
            let caller = Caller {
                agent_id: Some("asking".to_owned()),
                worktree_path: Some(path.clone()),
                cwd: done.clone(),
                hc_terminal: asking.split_once('/').map(|(_, there)| there.to_owned()),
                host: Some(HostContext { machine: "box".to_owned(), folder: done.clone() }),
            };
            let there = HcClient::connect_socket(&host.far_socket()).unwrap();
            let paths = tempest_core::config::Paths::new(Path::new(&home).join("data"));
            let asked = std::thread::spawn(move || {
                Control::new(there, paths, caller).archive_worktree(true, true)
            });
            eventually(cx, "the tool has its answer", |cx| {
                list(&host, &view, cx);
                asked.is_finished()
            });
            asked.join().unwrap().unwrap()
        };
        let told = ask_there(cx);
        assert!(!told.archiving && told.uncommitted_changes);
        let busy_tabs = told.busy_tabs;
        assert_eq!(busy_tabs, [BusyTab::new("The helper", Some("helper".to_owned()), "working")]);
        assert!(Path::new(&done).exists() && live(&host, &asking) && live(&host, &helper));

        assert!(ask_there(cx).archiving);
        eventually(cx, "the worktree is deleted there and leaves the sidebar", |cx| {
            !Path::new(&done).exists() && !kept_on_host(&view, &path, cx)
        });
        eventually(cx, "its terminals end", |_| !live(&host, &asking) && !live(&host, &helper));
        for address in [&elsewhere, &in_main, &same_id] {
            assert!(live(&host, address), "{address} goes on");
        }
        assert!(
            Path::new(&other).exists() && kept_on_host(&view, &format!("ssh://box{other}"), cx)
        );
        assert!(!client.get(&elsewhere).unwrap().labels.contains_key(labels::ARCHIVE_ANSWER));
        let links = std::fs::read_to_string(&links).unwrap();
        assert!(!links.contains("done-with"), "its issue is not that of what is made there next");
        // Its branch is kept.
        git(Path::new(&format!("{home}/app")), &["rev-parse", "--verify", "-q", "done-with"]);
        view.read_with(cx, |app, cx| assert!(app.core.read(cx).set_aside.is_empty()));
    }

    #[gpui_kit::test]
    fn a_worktree_on_a_host_that_holds_another_is_not_closed_for_nothing(cx: &mut TestAppContext) {
        let Some(host) = ScratchHost::start_with_isolated_home("far-nested") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let (scratch, view, cx) = app_on_repo(cx);
        let home = far_repo(&host, &scratch, &["outer"], &view, cx);
        let outer = format!("{home}/outer");
        let path = format!("ssh://box{outer}");
        let inner = format!("{outer}/.claude/worktrees/inner");
        git(Path::new(&outer), &["worktree", "add", "-q", "--detach", &inner]);
        let agent = far_terminal(&host.client, "agent", &outer, agent_that_is("working"));
        list(&host, &view, cx);

        // As the sidebar's × does.
        view.update_in(cx, |app, window, cx| app.remove_host_folder(&path, window, cx));
        let mut notice = String::new();
        eventually(cx, "it is refused or asked about", |cx| {
            notice = view.read_with(cx, |app, _| app.notice.clone_text()).unwrap_or_default();
            !notice.is_empty() || cx.has_pending_prompt()
        });
        assert!(!cx.has_pending_prompt(), "there is nothing to agree to");
        assert!(notice.contains("holds other worktrees (inner)"), "{notice}");
        assert!(live(&host, &agent) && Path::new(&inner).exists());
        assert!(kept_on_host(&view, &path, cx));

        // Nor is it asked about when its repository cannot be looked at just now.
        let clear = |cx: &mut VisualTestContext| {
            view.update(cx, |app, _| app.notice.set(String::new()));
        };
        clear(cx);
        let (git_dir, away) = (format!("{home}/app/.git"), format!("{home}/app/away"));
        std::fs::rename(&git_dir, &away).unwrap();
        view.update_in(cx, |app, window, cx| app.remove_host_folder(&path, window, cx));
        eventually(cx, "it is refused or asked about", |cx| {
            notice = view.read_with(cx, |app, _| app.notice.clone_text()).unwrap_or_default();
            !notice.is_empty() || cx.has_pending_prompt()
        });
        std::fs::rename(&away, &git_dir).unwrap();
        assert!(!cx.has_pending_prompt(), "it cannot be told what it holds");
        assert!(notice.contains("could not be deleted on box"), "{notice}");
        assert!(live(&host, &agent));
    }

    #[gpui_kit::test]
    fn the_name_of_one_busy_tab_does_not_give_away_the_password_in_another(
        cx: &mut TestAppContext,
    ) {
        let Some(host) = ScratchHost::start("archive-names") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = add_second_worktree(&scratch, "named", &view, cx);
        connect(&host, &view, cx);
        for id in ["PASSWORD=orchid-4827", "retry orchid-4827"] {
            let address = terminal(&host.client, id, "claude", &worktree, agent_that_is("working"));
            eventually(cx, "the agent has said what it is doing", |_| {
                host.client.get(&address).unwrap().status.is_some()
            });
        }
        list(&host, &view, cx);
        let terminals = SessionHost::from_client(host.client.clone()).hosted_on(None).unwrap();
        let busy = view.read_with(cx, |app, cx| {
            app.core.read(cx).busy_tabs(&worktree, "asking", &terminals, cx)
        });
        let names: Vec<&str> = busy.iter().map(|(_, tab)| tab.label.as_str()).collect();
        assert_eq!(names.len(), 2);
        assert!(names.iter().all(|name| name.starts_with("The ")), "{names:?}");
        assert!(names.iter().all(|name| !name.contains("4827")), "{names:?}");
    }

    #[gpui_kit::test]
    fn busy_terminals_with_the_same_id_are_each_told_of(cx: &mut TestAppContext) {
        let Some(host) = ScratchHost::start("archive-twins") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = add_second_worktree(&scratch, "twins", &view, cx);
        connect(&host, &view, cx);
        let start = |id: &str, folder: &str, state: &str| {
            terminal(&host.client, id, "claude", folder, agent_that_is(state))
        };
        let asking = start("asking", &worktree, "working");
        // Whichever of the two is listed last.
        let first = [start("first", &worktree, "working"), start("first", &worktree, "idle")];
        let last = [start("last", &worktree, "idle"), start("last", &worktree, "working")];
        // One in another worktree is not this one's, whatever its ID.
        let other = start("first", &scratch.worktree, "working");
        eventually(cx, "each agent has said what it is doing", |_| {
            let all = [&first[..], &last[..], std::slice::from_ref(&other)].concat();
            all.iter().all(|address| host.client.get(address).unwrap().status.is_some())
        });
        list(&host, &view, cx);
        let request = ArchiveRequest::new(false, false, now_ms());
        ask(&host, &asking, request, &view, cx);
        let ArchiveVerdict::Unconfirmed { busy_tabs, .. } = answer(&host, &asking, request, cx)
        else {
            panic!("two tabs are busy");
        };
        let busy: Vec<_> = busy_tabs.iter().filter_map(|tab| tab.agent_id.as_deref()).collect();
        assert_eq!(busy, ["first", "last"]);

        // All of its terminals end with it, and no other.
        let confirmed = ArchiveRequest::new(true, false, now_ms());
        ask(&host, &asking, confirmed, &view, cx);
        eventually(cx, "the worktree is archived", |_| !Path::new(&worktree).exists());
        eventually(cx, "its terminals end", |_| {
            !first.iter().chain(&last).any(|address| live(&host, address))
        });
        assert!(live(&host, &other));
    }

    #[gpui_kit::test]
    fn a_terminal_ends_only_with_the_worktree_it_is_known_to_be_in(cx: &mut TestAppContext) {
        let Some(host) = ScratchHost::start("archive-which") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let (scratch, view, cx) = app_on_repo(cx);
        let renamed = add_second_worktree(&scratch, "renamed", &view, cx);
        connect(&host, &view, cx);
        // Two with the ID of its tab. The first has the path from before the rename.
        let was = Path::new(&renamed).with_file_name("was").to_string_lossy().into_owned();
        let displaced =
            terminal(&host.client, "build", "claude", &renamed, agent_that_is("working"));
        let old = [(labels::WORKTREE, was.as_str()), (labels::LABEL, "Deploy")];
        let old = old.map(|(name, value)| (name.to_owned(), value.to_owned()));
        host.client.label(&displaced, &old.into()).unwrap();
        let shown = terminal(&host.client, "build", "claude", &renamed, agent_that_is("idle"));
        list(&host, &view, cx);
        view.update_in(cx, |app, window, cx| {
            app.select_worktree(&renamed, window, cx);
            let pane = app.current_pane(cx).unwrap().id.clone();
            let mut tab = PaneTab::new(PaneTabKind::Claude, "Build");
            tab.terminal_id = Some("build".to_owned());
            app.add_tab(&pane, tab, window, cx);
            // A tab on a host has the same ID too.
            let mut tab = PaneTab::new(PaneTabKind::Claude, "Far");
            tab.terminal_id = Some("build".to_owned());
            let far = PaneNode::Leaf(Pane::new(Some(tab)));
            app.core.update(cx, |core, _| {
                let session = core.session.as_mut().unwrap();
                session.save_pane_state("ssh://box/a", far.to_state());
            });
        });
        let mut here = SessionHost::from_client(host.client.clone()).hosted_on(None).unwrap();
        // The worktree gets a shell when it is shown.
        here.retain(|terminal| terminal.labels[labels::TERMINAL] == "build");
        let found = |path: &str, terminals: &[HcTerminal], cx: &mut VisualTestContext| {
            view.read_with(cx, |app, cx| {
                let found = app.core.read(cx).terminals_in(path, terminals);
                let found = found.into_iter();
                found
                    .map(|it| (it.terminal.address.clone(), it.name, it.is_sure))
                    .collect::<Vec<_>>()
            })
        };
        let told_of = (displaced.clone(), "Deploy".to_owned(), false);
        let mut both = vec![told_of.clone(), (shown.clone(), "Build".to_owned(), true)];
        both.sort();
        let mut in_renamed = found(&renamed, &here, cx);
        in_renamed.sort();
        assert_eq!(in_renamed, both);
        assert_eq!(found(&was, &here, cx), [told_of]);

        // The app knows of none on the host. Of two there, each goes by its label.
        let far = |address: &str, folder: &str| {
            let mut far = here[0].clone();
            far.address = address.to_owned();
            far.labels.insert(labels::WORKTREE.to_owned(), format!("ssh://box{folder}"));
            far.labels.insert(labels::LABEL.to_owned(), "Labelled".to_owned());
            far
        };
        let there = [far("box/t2", "/a"), far("box/t3", "/b")];
        let sure = |path: &str, terminals: &[HcTerminal], cx: &mut VisualTestContext| {
            let found = found(path, terminals, cx).into_iter().filter(|(_, _, is_sure)| *is_sure);
            found.map(|(address, name, _)| (address, name)).collect::<Vec<_>>()
        };
        let labelled = |address: &str| vec![(address.to_owned(), "Labelled".to_owned())];
        assert_eq!(sure("ssh://box/a", &there, cx), labelled("box/t2"));
        assert_eq!(sure("ssh://box/b", &there, cx), []);
        // One alone is the tab's.
        let alone = [far("box/t3", "/b")];
        assert_eq!(sure("ssh://box/a", &alone, cx), [("box/t3".to_owned(), "Far".to_owned())]);
    }

    #[gpui_kit::test]
    fn what_one_terminal_was_told_is_not_confirmed_by_another_with_its_id(cx: &mut TestAppContext) {
        let Some(host) = ScratchHost::start("archive-swap") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let (scratch, view, cx) = app_on_repo(cx);
        let before = add_second_worktree(&scratch, "before", &view, cx);
        let after = add_second_worktree(&scratch, "after", &view, cx);
        for worktree in [&before, &after] {
            std::fs::write(Path::new(worktree).join("notes.txt"), "not committed\n").unwrap();
        }
        connect(&host, &view, cx);
        let start = |folder: &str| {
            terminal(&host.client, "asking", "claude", folder, agent_that_is("working"))
        };
        let loses = |verdict| {
            matches!(verdict, ArchiveVerdict::Unconfirmed { uncommitted_changes: true, .. })
        };
        let first = start(&before);
        list(&host, &view, cx);
        let request = ArchiveRequest::new(false, false, now_ms());
        ask(&host, &first, request, &view, cx);
        assert!(loses(answer(&host, &first, request, cx)));

        let ended = host.client.get(&first).unwrap();
        SessionHost::from_client(host.client.clone()).end(&ended).unwrap();
        let second = start(&after);
        list(&host, &view, cx);
        let request = ArchiveRequest::new(true, true, now_ms());
        ask(&host, &second, request, &view, cx);
        assert!(loses(answer(&host, &second, request, cx)), "it was never told of these");
        assert!(Path::new(&after).join("notes.txt").exists());
    }

    #[gpui_kit::test]
    fn a_file_in_a_folder_that_tells_its_name_to_be_a_password_is_not_named(
        cx: &mut TestAppContext,
    ) {
        let Some(host) = ScratchHost::start("archive-file") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = add_second_worktree(&scratch, "files", &view, cx);
        view.update_in(cx, |app, window, cx| app.select_worktree(&worktree, window, cx));
        cx.run_until_parked();
        for (folder, name) in [("PASSWORD=", "orchid-4827"), ("stage", "lilac-7391")] {
            let folder = Path::new(&worktree).join(folder);
            std::fs::create_dir(&folder).unwrap();
            std::fs::write(folder.join(name), "as it was\n").unwrap();
            let file = folder.join(name).to_string_lossy().into_owned();
            view.update_in(cx, |app, window, cx| app.open_file(&file, None, None, window, cx));
            let mut editor = None;
            eventually(cx, "the file is open", |cx| {
                editor = view.read_with(cx, |app, cx| {
                    let mut editors = app.core.read(cx).editors.values();
                    let has_read = |editor: &&Entity<crate::editor_view::EditorView>| {
                        let editor = editor.read(cx);
                        editor.path() == Path::new(&file) && !editor.text(cx).is_empty()
                    };
                    editors.find(has_read).cloned()
                });
                editor.is_some()
            });
            editor.unwrap().update_in(cx, |editor, window, cx| {
                editor.set_text_for_test("typed and not saved\n", window, cx);
            });
        }
        connect(&host, &view, cx);
        let asking =
            terminal(&host.client, "asking", "claude", &worktree, agent_that_is("working"));
        list(&host, &view, cx);
        let request = ArchiveRequest::new(false, false, now_ms());
        ask(&host, &asking, request, &view, cx);
        let ArchiveVerdict::Unconfirmed { busy_tabs, .. } = answer(&host, &asking, request, cx)
        else {
            panic!("a file is not saved");
        };
        let named: Vec<&str> = busy_tabs.iter().map(|tab| tab.label.as_str()).collect();
        assert!(named.len() == 2 && named[0] == "lilac-7391", "{named:?}");
        assert!(!named[1].contains("4827"), "{named:?}");

        // A program can tell it too, together with the folder the file is in.
        let mut program = host.client.get(&asking).unwrap();
        program.address = "t99".to_owned();
        program.labels.insert(labels::TERMINAL.to_owned(), "build".to_owned());
        program.labels.insert(labels::KIND.to_owned(), "shell".to_owned());
        program.foreground = Some(tempest_hc::Foreground {
            pid: 1,
            name: "mysql -p'stage/lilac-7391'".to_owned(),
            argv: Vec::new(),
            cwd: String::new(),
        });
        let busy = view.read_with(cx, |app, cx| {
            app.core.read(cx).busy_tabs(&worktree, &asking, &[program], cx)
        });
        assert!(busy.len() == 3 && busy[0].1.doing.starts_with("running mysql"), "{busy:?}");
        assert!(!format!("{busy:?}").contains("7391"), "{busy:?}");
    }

    #[gpui_kit::test]
    fn a_losing_contestant_on_a_host_that_holds_a_worktree_keeps_its_tabs(cx: &mut TestAppContext) {
        let Some(host) = ScratchHost::start_with_isolated_home("far-losers") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let (scratch, view, cx) = app_on_repo(cx);
        let names = ["win", "held", "later", "typed", "gone"];
        let home = far_repo(&host, &scratch, &names, &view, cx);
        let nest = |outer: &str| {
            let inner = format!("{home}/{outer}/.claude/worktrees/inner-{outer}");
            git(
                Path::new(&format!("{home}/{outer}")),
                &["worktree", "add", "-q", "--detach", &inner],
            );
        };
        nest("held");
        let [held, later, typed, gone] = ["held", "later", "typed", "gone"].map(|name| {
            let sleep = ["/bin/sleep", "600"].map(str::to_owned).to_vec();
            let shell = far_terminal(&host.client, name, &format!("{home}/{name}"), sleep);
            // One with an agent in it is not deleted at all.
            let kind = BTreeMap::from([(labels::KIND.to_owned(), "shell".to_owned())]);
            host.client.label(&shell, &kind).unwrap();
            shell
        });
        list(&host, &view, cx);
        let has_tab = |name: &str, cx: &mut VisualTestContext| {
            view.read_with(cx, |app, cx| {
                let tree = app.core.read(cx).trees.get(&format!("ssh://box{home}/{name}"));
                let panes = tree.map(|tree| tree.all_panes()).unwrap_or_default();
                panes
                    .iter()
                    .flat_map(|pane| &pane.tabs)
                    .any(|tab| tab.terminal_id.as_deref() == Some(name))
            })
        };
        for name in ["held", "later", "typed", "gone"] {
            let path = format!("ssh://box{home}/{name}");
            view.update_in(cx, |app, window, cx| {
                app.select_worktree(&path, window, cx);
                let pane = app.current_pane(cx).unwrap().id.clone();
                let mut tab = PaneTab::new(PaneTabKind::Shell, name);
                tab.terminal_id = Some(name.to_owned());
                app.add_tab(&pane, tab, window, cx);
            });
        }
        let contestants = names.map(|name| {
            let path = format!("ssh://box{home}/{name}");
            json!({
                "id": name, "agent": "claude", "worktreeId": path, "worktreeName": name,
                "worktreePath": path, "branchName": name, "hostRepo": format!("{home}/app"),
            })
        });
        let run = json!({
            "id": "run", "name": "run", "repoId": "app", "repoPath": "/app", "repoName": "app",
            "prompt": "", "baseLabel": "main", "baseCommit": "c0", "createdAtMs": 1,
            "contestants": contestants,
        });
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| core.record_run(run));
            app.notice.set(String::new());
            app.keep_contestant("run".into(), format!("ssh://box{home}/win"), window, cx);
        });
        let said = |cx: &mut VisualTestContext| {
            view.read_with(cx, |app, _| app.notice.clone_text()).unwrap_or_default()
        };
        eventually(cx, "the others are asked about", |cx| {
            let said = said(cx);
            assert!(cx.has_pending_prompt() || said.is_empty(), "{said}");
            cx.has_pending_prompt()
        });
        // Said at once of the one that held another before, and not asked about it.
        let skipped = said(cx);
        assert!(skipped.contains("held (It holds other worktrees (inner-held)"), "{skipped}");
        let (_, asked) = cx.pending_prompt().unwrap();
        assert!(asked.contains("later on box") && !asked.contains("held on box"), "{asked}");

        // What is made while the question is open keeps its worktree, and its tabs.
        nest("later");
        std::fs::write(format!("{home}/typed/new.txt"), "not asked about\n").unwrap();
        cx.simulate_prompt_answer("Delete with Branches");
        eventually(cx, "the one that holds none is deleted", |_| {
            !Path::new(&format!("{home}/gone")).exists() && !live(&host, &gone)
        });
        eventually(cx, "the other is said to stay", |cx| {
            said(cx).contains("later could not be deleted on box: It holds other worktrees")
        });
        let why = said(cx);
        assert!(why.contains("typed could not be deleted on box: It has uncommitted"), "{why}");
        for (name, address) in [("held", &held), ("later", &later), ("typed", &typed)] {
            assert!(live(&host, address) && has_tab(name, cx), "{name}");
            assert!(kept_on_host(&view, &format!("ssh://box{home}/{name}"), cx), "{name}");
        }
    }

    #[gpui_kit::test]
    fn a_losing_contestant_on_a_host_that_gets_an_agent_or_unsaved_editor_while_asked_keeps_its_tabs(
        cx: &mut TestAppContext,
    ) {
        let Some(host) = ScratchHost::start_with_isolated_home("far-busy-prompt") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let (scratch, view, cx) = app_on_repo(cx);
        let names = ["win", "agent", "hc_agent", "edited", "gone"];
        let home = far_repo(&host, &scratch, &names, &view, cx);
        let edited_dir = format!("{home}/edited");
        std::fs::write(format!("{edited_dir}/tracked.txt"), "clean\n").unwrap();
        git(Path::new(&edited_dir), &["add", "tracked.txt"]);
        git(
            Path::new(&edited_dir),
            &[
                "-c",
                "user.name=Tester",
                "-c",
                "user.email=tester@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "add tracked",
            ],
        );

        let sleep = || ["/bin/sleep", "600"].map(str::to_owned).to_vec();
        let [agent_shell, hc_agent_shell, edited_shell, gone_shell] =
            ["agent", "hc_agent", "edited", "gone"].map(|name| {
                let shell = far_terminal(&host.client, name, &format!("{home}/{name}"), sleep());
                let kind = BTreeMap::from([(labels::KIND.to_owned(), "shell".to_owned())]);
                host.client.label(&shell, &kind).unwrap();
                shell
            });
        list(&host, &view, cx);

        let has_tab = |name: &str, cx: &mut VisualTestContext| {
            view.read_with(cx, |app, cx| {
                let tree = app.core.read(cx).trees.get(&format!("ssh://box{home}/{name}"));
                let panes = tree.map(|tree| tree.all_panes()).unwrap_or_default();
                panes
                    .iter()
                    .flat_map(|pane| &pane.tabs)
                    .any(|tab| tab.terminal_id.as_deref() == Some(name))
            })
        };
        for name in ["agent", "hc_agent", "edited", "gone"] {
            let path = format!("ssh://box{home}/{name}");
            view.update_in(cx, |app, window, cx| {
                app.select_worktree(&path, window, cx);
                let pane = app.current_pane(cx).unwrap().id.clone();
                let mut tab = PaneTab::new(PaneTabKind::Shell, name);
                tab.terminal_id = Some(name.to_owned());
                app.add_tab(&pane, tab, window, cx);
            });
        }

        // Open a clean editor in `edited` before Keep asks.
        let edited_ssh = format!("ssh://box{home}/edited");
        let remote_file = format!("{edited_ssh}/tracked.txt");
        view.update_in(cx, |app, window, cx| {
            app.select_worktree(&edited_ssh, window, cx);
            app.open_file(
                &remote_file,
                None,
                Some(tempest_core::pane::EditorType::BuiltIn),
                window,
                cx,
            );
        });
        let find_editor = |cx: &mut VisualTestContext| {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .editors
                    .values()
                    .find(|ed| ed.read(cx).path() == Path::new(&remote_file))
                    .cloned()
            })
        };
        eventually(cx, "remote tracked file loads cleanly in editor", |cx| {
            find_editor(cx)
                .is_some_and(|ed| ed.read_with(cx, |ed, cx| ed.text_for_test(cx).is_some()))
        });
        let ed = find_editor(cx).unwrap();

        let contestants = names.map(|name| {
            let path = format!("ssh://box{home}/{name}");
            json!({
                "id": name, "agent": "claude", "worktreeId": path, "worktreeName": name,
                "worktreePath": path, "branchName": name, "hostRepo": format!("{home}/app"),
            })
        });
        let run = json!({
            "id": "run", "name": "run", "repoId": "app", "repoPath": "/app", "repoName": "app",
            "prompt": "", "baseLabel": "main", "baseCommit": "c0", "createdAtMs": 1,
            "contestants": contestants,
        });
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| core.record_run(run));
            app.notice.set(String::new());
            app.keep_contestant("run".into(), format!("ssh://box{home}/win"), window, cx);
        });
        let said = |cx: &mut VisualTestContext| {
            view.read_with(cx, |app, _| app.notice.clone_text()).unwrap_or_default()
        };
        eventually(cx, "host losers are asked about", |cx| {
            let said = said(cx);
            assert!(cx.has_pending_prompt() || said.is_empty(), "{said}");
            cx.has_pending_prompt()
        });
        let (_, asked) = cx.pending_prompt().unwrap();
        for name in ["agent", "hc_agent", "edited", "gone"] {
            assert!(asked.contains(&format!("{name} on box")), "{asked}");
        }

        // While the confirmation prompt is open:
        // 1. An agent starts in `agent` and is known to the app.
        let started_agent =
            far_terminal(&host.client, "agent-run", &format!("{home}/agent"), sleep());
        list(&host, &view, cx);
        // 2. An agent starts in `hc_agent` on herdr-core without the app having synced it yet.
        let started_hc_agent =
            far_terminal(&host.client, "hc-agent-run", &format!("{home}/hc_agent"), sleep());
        // 3. The clean editor in `edited` gains unsaved text.
        ed.update_in(cx, |ed, window, cx| {
            ed.set_text_for_test("unsaved while asked\n", window, cx)
        });

        cx.simulate_prompt_answer("Delete with Branches");
        eventually(cx, "the untouched loser is deleted", |_| {
            !Path::new(&format!("{home}/gone")).exists() && !live(&host, &gone_shell)
        });
        eventually(cx, "notice explains every skipped host loser", |cx| {
            let why = said(cx);
            why.contains("Skipped agent on box: its agent is running or busy.")
                && why.contains("Skipped hc_agent on box: its agent is running or busy.")
                && why.contains("Skipped edited on box: it has unsaved editor changes.")
        });
        for (name, address) in
            [("agent", &agent_shell), ("hc_agent", &hc_agent_shell), ("edited", &edited_shell)]
        {
            assert!(Path::new(&format!("{home}/{name}")).is_dir(), "{name}");
            assert!(live(&host, address) && has_tab(name, cx), "{name}");
            assert!(kept_on_host(&view, &format!("ssh://box{home}/{name}"), cx), "{name}");
        }
        assert!(live(&host, &started_agent), "started agent must not be killed");
        assert!(live(&host, &started_hc_agent), "herdr-core-only agent must not be killed");
        assert_eq!(ed.read_with(cx, |ed, cx| ed.text(cx)), "unsaved while asked\n");
        assert!(find_editor(cx).is_some(), "unsaved editor tab must remain open");
    }

    #[gpui_kit::test]
    fn a_losing_contestant_on_a_host_that_becomes_busy_while_earlier_losers_delete_keeps_its_tabs(
        cx: &mut TestAppContext,
    ) {
        let Some(host) = ScratchHost::start_with_isolated_home("far-busy-mid") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let (scratch, view, cx) = app_on_repo(cx);
        let names = ["win", "first", "mid_agent", "mid_edited"];
        let home = far_repo(&host, &scratch, &names, &view, cx);
        let mid_edited_dir = format!("{home}/mid_edited");
        std::fs::write(format!("{mid_edited_dir}/tracked.txt"), "clean\n").unwrap();
        git(Path::new(&mid_edited_dir), &["add", "tracked.txt"]);
        git(
            Path::new(&mid_edited_dir),
            &[
                "-c",
                "user.name=Tester",
                "-c",
                "user.email=tester@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "add tracked",
            ],
        );

        let sleep = || ["/bin/sleep", "600"].map(str::to_owned).to_vec();
        let [first_shell, mid_agent_shell, mid_edited_shell] = ["first", "mid_agent", "mid_edited"]
            .map(|name| {
                let shell = far_terminal(&host.client, name, &format!("{home}/{name}"), sleep());
                let kind = BTreeMap::from([(labels::KIND.to_owned(), "shell".to_owned())]);
                host.client.label(&shell, &kind).unwrap();
                shell
            });
        list(&host, &view, cx);

        let has_tab = |name: &str, cx: &mut VisualTestContext| {
            view.read_with(cx, |app, cx| {
                let tree = app.core.read(cx).trees.get(&format!("ssh://box{home}/{name}"));
                let panes = tree.map(|tree| tree.all_panes()).unwrap_or_default();
                panes
                    .iter()
                    .flat_map(|pane| &pane.tabs)
                    .any(|tab| tab.terminal_id.as_deref() == Some(name))
            })
        };
        for name in ["first", "mid_agent", "mid_edited"] {
            let path = format!("ssh://box{home}/{name}");
            view.update_in(cx, |app, window, cx| {
                app.select_worktree(&path, window, cx);
                let pane = app.current_pane(cx).unwrap().id.clone();
                let mut tab = PaneTab::new(PaneTabKind::Shell, name);
                tab.terminal_id = Some(name.to_owned());
                app.add_tab(&pane, tab, window, cx);
            });
        }

        let mid_edited_ssh = format!("ssh://box{home}/mid_edited");
        let remote_file = format!("{mid_edited_ssh}/tracked.txt");
        view.update_in(cx, |app, window, cx| {
            app.select_worktree(&mid_edited_ssh, window, cx);
            app.open_file(
                &remote_file,
                None,
                Some(tempest_core::pane::EditorType::BuiltIn),
                window,
                cx,
            );
        });
        let find_editor = |cx: &mut VisualTestContext| {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .editors
                    .values()
                    .find(|ed| ed.read(cx).path() == Path::new(&remote_file))
                    .cloned()
            })
        };
        eventually(cx, "remote tracked file loads cleanly in editor", |cx| {
            find_editor(cx)
                .is_some_and(|ed| ed.read_with(cx, |ed, cx| ed.text_for_test(cx).is_some()))
        });
        let ed = find_editor(cx).unwrap();

        // Trigger right as `first` is forgotten (before `mid_agent` and `mid_edited` are deleted).
        let first_ssh = format!("ssh://box{home}/first");
        let mid_agent_dir = format!("{home}/mid_agent");
        let triggered = std::rc::Rc::new(std::cell::Cell::new(false));
        let started_mid_agent: std::sync::Arc<parking_lot::Mutex<Option<String>>> =
            std::sync::Arc::new(parking_lot::Mutex::new(None));
        {
            let triggered = triggered.clone();
            let started_mid_agent = started_mid_agent.clone();
            let client = host.client.clone();
            let ed = ed.clone();
            view.update_in(cx, |app, window, cx| {
                cx.observe_in(&app.core, window, move |_, core, window, cx| {
                    if triggered.get() || core.read(cx).host_folders.find(&first_ssh).is_some() {
                        return;
                    }
                    triggered.set(true);
                    ed.update(cx, |ed, cx| {
                        ed.set_text_for_test("unsaved while deleting earlier loser\n", window, cx);
                    });
                    let addr = far_terminal(
                        &client,
                        "mid-agent-run",
                        &mid_agent_dir,
                        ["/bin/sleep", "600"].map(str::to_owned).to_vec(),
                    );
                    *started_mid_agent.lock() = Some(addr);
                })
                .detach();
            });
        }

        let contestants = names.map(|name| {
            let path = format!("ssh://box{home}/{name}");
            json!({
                "id": name, "agent": "claude", "worktreeId": path, "worktreeName": name,
                "worktreePath": path, "branchName": name, "hostRepo": format!("{home}/app"),
            })
        });
        let run = json!({
            "id": "run", "name": "run", "repoId": "app", "repoPath": "/app", "repoName": "app",
            "prompt": "", "baseLabel": "main", "baseCommit": "c0", "createdAtMs": 1,
            "contestants": contestants,
        });
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| core.record_run(run));
            app.notice.set(String::new());
            app.keep_contestant("run".into(), format!("ssh://box{home}/win"), window, cx);
        });
        let said = |cx: &mut VisualTestContext| {
            view.read_with(cx, |app, _| app.notice.clone_text()).unwrap_or_default()
        };
        eventually(cx, "host losers are asked about", |cx| {
            let said = said(cx);
            assert!(cx.has_pending_prompt() || said.is_empty(), "{said}");
            cx.has_pending_prompt()
        });
        cx.simulate_prompt_answer("Delete with Branches");
        eventually(cx, "first loser is deleted", |_| {
            !Path::new(&format!("{home}/first")).exists() && !live(&host, &first_shell)
        });
        eventually(cx, "notice explains both mid-deletion skips", |cx| {
            let why = said(cx);
            why.contains("Skipped mid_agent on box: its agent is running or busy.")
                && why.contains("Skipped mid_edited on box: it has unsaved editor changes.")
        });
        assert!(triggered.get(), "mid-deletion mutation should have triggered");
        for (name, address) in [("mid_agent", &mid_agent_shell), ("mid_edited", &mid_edited_shell)]
        {
            assert!(Path::new(&format!("{home}/{name}")).is_dir(), "{name}");
            assert!(live(&host, address) && has_tab(name, cx), "{name}");
            assert!(kept_on_host(&view, &format!("ssh://box{home}/{name}"), cx), "{name}");
        }
        let mid_agent_addr = started_mid_agent.lock().clone().expect("mid agent started");
        assert!(live(&host, &mid_agent_addr), "agent started mid-deletion must stay live");
        assert_eq!(
            ed.read_with(cx, |ed, cx| ed.text(cx)),
            "unsaved while deleting earlier loser\n"
        );
        assert!(find_editor(cx).is_some(), "unsaved editor tab must remain open");
    }

    #[gpui_kit::test]
    fn a_late_refusal_does_not_take_the_place_of_a_newer_answer(cx: &mut TestAppContext) {
        let Some(host) = ScratchHost::start("archive-late") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = add_second_worktree(&scratch, "asked-twice", &view, cx);
        connect(&host, &view, cx);
        let asking =
            terminal(&host.client, "asking", "claude", &worktree, agent_that_is("working"));
        list(&host, &view, cx);

        // The second request has its answer when the first one fails, which the app
        // may not have heard of when it makes up its mind.
        let first = ArchiveRequest::new(false, false, now_ms());
        let second = ArchiveRequest::new(false, false, now_ms());
        let answered = ArchiveAnswer { id: second.id, verdict: ArchiveVerdict::refused("busy") };
        let now = [
            (labels::ARCHIVE.to_owned(), to_label(&second)),
            (labels::ARCHIVE_ANSWER.to_owned(), to_label(&answered)),
        ];
        host.client.label(&asking, &now.into()).unwrap();
        let told = (asking.clone(), ArchiveReport::default());
        for has_heard in [true, false] {
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, cx| {
                    core.archives_asked.clear();
                    core.archives_told.insert("asking".to_owned(), told.clone());
                    let hosted = core.hosted.get_mut("asking").unwrap();
                    let kept = std::mem::replace(&mut hosted.worktree, "/none".to_owned());
                    core.archive_asked("asking", &to_label(&first), cx);
                    core.hosted.get_mut("asking").unwrap().worktree = kept;
                    if has_heard {
                        core.archive_asked("asking", &to_label(&second), cx);
                    }
                });
            });
            for _ in 0..5 {
                cx.run_until_parked();
                std::thread::sleep(Duration::from_millis(100));
            }
            let labels = host.client.get(&asking).unwrap().labels;
            let answer = from_label::<ArchiveAnswer>(&labels[labels::ARCHIVE_ANSWER]).unwrap();
            assert_eq!(answer.id, second.id, "{has_heard}: {:?}", answer.verdict);
            // Once a refusal is decided on, what an earlier answer told is not
            // there to be confirmed, also by a request that comes right after.
            view.read_with(cx, |app, cx| {
                let told = &app.core.read(cx).archives_told;
                assert_eq!(told.contains_key("asking"), has_heard);
            });
        }
        // Nor does what an older answer told count once it has asked again.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.archives_asked.insert("asking".to_owned(), second.id);
                core.archive_told("asking", first.id, told.clone());
                assert!(!core.archives_told.contains_key("asking"));
                core.archive_told("asking", second.id, told.clone());
                assert!(core.archives_told.contains_key("asking"));
            })
        });
    }

    #[gpui_kit::test]
    fn a_worktree_on_a_host_that_gets_changes_meanwhile_is_kept_with_its_tabs(
        cx: &mut TestAppContext,
    ) {
        let Some(host) = ScratchHost::start_with_isolated_home("far-late") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let (scratch, view, cx) = app_on_repo(cx);
        // What the user is told does not show a password in its name.
        let name = "PASSWORD=orchid-4827";
        let home = far_repo(&host, &scratch, &[name], &view, cx);
        let kept = format!("{home}/{name}");
        let path = format!("ssh://box{kept}");
        // Writes a file as it is ended, which is after the app has looked.
        let script = "trap 'echo late > late.txt; exit' HUP TERM; \
                      printf '\\033]7501;state=working:app=claude\\033\\\\'; \
                      while :; do sleep 0.05; done";
        let argv = ["/bin/sh", "-c", script].map(str::to_owned).to_vec();
        let asking = far_terminal(&host.client, "asking", &kept, argv);
        eventually(cx, "the agent has said what it is doing", |_| {
            host.client.get(&asking).unwrap().status.is_some()
        });
        list(&host, &view, cx);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.ensure_worktree_tree(&path, cx);
                core.save_tree(&path, cx);
            })
        });
        let tabs = |cx: &mut VisualTestContext| {
            view.read_with(cx, |app, cx| {
                let session = app.core.read(cx).session.as_ref().unwrap();
                session.pane_state(&path).map_or(0, |tree| tree.tabs().len())
            })
        };
        let had = tabs(cx);
        assert!(had > 0, "its tabs are saved");

        ask(&host, &asking, ArchiveRequest::new(false, false, now_ms()), &view, cx);
        let mut notice = String::new();
        eventually(cx, "the user is told that it began", |cx| {
            let told = view.read_with(cx, |app, cx| app.core.read(cx).notice.clone_text());
            notice = told.unwrap_or_default();
            !notice.is_empty()
        });
        assert!(!notice.contains("4827"), "{notice}");
        eventually(cx, "the user is told", |cx| {
            let told = view.read_with(cx, |app, cx| app.core.read(cx).notice.clone_text());
            notice = told.unwrap_or_default();
            notice.contains("not archived")
        });
        assert!(notice.contains("on box was not archived after all"), "{notice}");
        assert!(!notice.contains("4827"), "{notice}");
        assert!(notice.contains("It has uncommitted changes"), "{notice}");
        assert!(Path::new(&kept).join("late.txt").exists());
        assert!(kept_on_host(&view, &path, cx));
        assert_eq!(tabs(cx), had);
        view.read_with(cx, |app, cx| assert!(app.core.read(cx).set_aside.is_empty()));
    }

    #[gpui_kit::test]
    fn what_turns_up_after_an_agent_was_answered_is_kept_and_the_user_told(
        cx: &mut TestAppContext,
    ) {
        let Some(host) = ScratchHost::start("archive-late") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let (scratch, view, cx) = app_on_repo(cx);
        let kept = add_second_worktree(&scratch, "kept", &view, cx);
        let agreed = add_second_worktree(&scratch, "agreed", &view, cx);
        set_archive_script(&scratch, "echo hello > handoff.txt", &view, cx);
        connect(&host, &view, cx);
        let start = |id: &str, folder: &str| {
            terminal(&host.client, id, "claude", folder, agent_that_is("working"))
        };
        let (asking, other) = (start("asking", &kept), start("other", &agreed));
        list(&host, &view, cx);

        // It was told of no changes, so agreeing to lose them counts for nothing.
        ask(&host, &asking, ArchiveRequest::new(false, true, now_ms()), &view, cx);
        let mut notice = String::new();
        eventually(cx, "the user is told", |cx| {
            let told = view.read_with(cx, |app, cx| app.core.read(cx).notice.clone_text());
            notice = told.unwrap_or_default();
            notice.contains("not archived")
        });
        assert!(notice.contains("kept was not archived after all"), "{notice}");
        assert!(notice.contains("it has uncommitted changes"), "{notice}");
        assert!(notice.contains("Its archive script may have written them"), "{notice}");
        assert!(Path::new(&kept).join("handoff.txt").exists() && listed(&view, &kept, cx));
        eventually(cx, "the agent that asked ends", |_| !live(&host, &asking));

        // Where it was told of some and that was confirmed, the script's go as well.
        std::fs::write(Path::new(&agreed).join("notes.txt"), "not committed\n").unwrap();
        let first = ArchiveRequest::new(false, false, now_ms());
        ask(&host, &other, first, &view, cx);
        let told = answer(&host, &other, first, cx);
        assert!(matches!(told, ArchiveVerdict::Unconfirmed { uncommitted_changes: true, .. }));
        ask(&host, &other, ArchiveRequest::new(false, true, now_ms()), &view, cx);
        eventually(cx, "the worktree is archived", |cx| {
            !Path::new(&agreed).exists() && !listed(&view, &agreed, cx)
        });
    }

    #[gpui_kit::test]
    fn what_an_answer_nobody_read_says_cannot_be_confirmed(cx: &mut TestAppContext) {
        let Some(host) = ScratchHost::start("archive-unread") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = add_second_worktree(&scratch, "unread", &view, cx);
        connect(&host, &view, cx);
        let asking =
            terminal(&host.client, "asking", "claude", &worktree, agent_that_is("working"));
        list(&host, &view, cx);
        std::fs::write(Path::new(&worktree).join("notes.txt"), "not committed\n").unwrap();
        let changes = ArchiveVerdict::Unconfirmed {
            busy_tabs: Vec::new(),
            more_busy_tabs: 0,
            uncommitted_changes: true,
            changes_unknown: None,
            submodule_commits: false,
        };
        let ask = |sure, cx: &mut VisualTestContext| {
            let request = ArchiveRequest::new(sure, sure, now_ms());
            ask(&host, &asking, request, &view, cx);
            request
        };
        let relist = |inner: &str, there, cx: &mut VisualTestContext| {
            view.update(cx, |app, cx| app.core.update(cx, |core, cx| core.refresh_worktrees(cx)));
            eventually(cx, "the worktrees are listed again", |cx| {
                listed(&view, inner, cx) == there
            });
        };

        // The one that asked lost herdr-core before it had the answer.
        let lost = ask(false, cx);
        assert_eq!(unread_answer(&host, &asking, lost, cx), changes);
        let again = ask(true, cx);
        assert_eq!(unread_answer(&host, &asking, again, cx), changes);

        // A refusal takes the place of that one, and is read. It says nothing
        // of the changes.
        let inner = Path::new(&worktree).join("inner").to_string_lossy().into_owned();
        git(&scratch.repo, &["worktree", "add", "-q", "-b", "inner", &inner]);
        relist(&inner, true, cx);
        let refused = ask(true, cx);
        let verdict = answer(&host, &asking, refused, cx);
        assert!(matches!(verdict, ArchiveVerdict::Refused { .. }), "{verdict:?}");
        git(&scratch.repo, &["worktree", "remove", &inner]);
        relist(&inner, false, cx);
        let told = ask(true, cx);
        assert_eq!(answer(&host, &asking, told, cx), changes);
        assert!(Path::new(&worktree).join("notes.txt").exists() && live(&host, &asking));

        // That one was read.
        ask(true, cx);
        eventually(cx, "the worktree is archived", |_| !Path::new(&worktree).exists());
    }

    #[gpui_kit::test]
    fn a_running_script_and_an_unsaved_editor_are_busy_tabs(cx: &mut TestAppContext) {
        let Some(host) = ScratchHost::start("archive-tabs") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = add_second_worktree(&scratch, "tabs", &view, cx);
        view.update_in(cx, |app, window, cx| app.select_worktree(&worktree, window, cx));
        cx.run_until_parked();
        let script = |name: &str, script: &str| ScriptChoice {
            source: "Custom",
            name: name.to_owned(),
            script: Some(script.to_owned()),
            script_path: None,
            parameters: Vec::new(),
            output_behavior: ScriptOutputBehavior::KeepOpen,
        };
        let running = |cx: &mut VisualTestContext| {
            view.read_with(cx, |app, cx| app.core.read(cx).running_scripts(&worktree, cx))
        };
        for choice in [script("Server", "sleep 600"), script("Build", "true")] {
            view.update_in(cx, |app, window, cx| {
                app.run_script(worktree.clone(), choice, window, cx)
            });
        }
        eventually(cx, "one script has ended and the other runs", |cx| {
            let started = view.read_with(cx, |app, cx| {
                app.core.read(cx).run_terminals().filter(|(path, _, _)| *path == worktree).count()
            });
            started == 2 && running(cx).iter().map(|(_, name)| name).eq(["Server"])
        });

        let file = Path::new(&worktree).join("notes.txt").to_string_lossy().into_owned();
        view.update_in(cx, |app, window, cx| {
            app.open_file(&file, None, None, window, cx);
        });
        let mut editor = None;
        eventually(cx, "the file is open", |cx| {
            editor = view.read_with(cx, |app, cx| {
                let editors = &app.core.read(cx).editors;
                editors.values().find(|editor| !editor.read(cx).text(cx).is_empty()).cloned()
            });
            editor.is_some()
        });
        editor.unwrap().update_in(cx, |editor, window, cx| {
            editor.set_text_for_test("typed and not saved\n", window, cx);
        });

        // An agent's tab goes by the name the user sees.
        connect(&host, &view, cx);
        let asking =
            terminal(&host.client, "asking", "claude", &worktree, agent_that_is("working"));
        let helper = terminal(&host.client, "helper", "pi", &worktree, agent_that_is("blocked"));
        eventually(cx, "the helper has said it waits", |_| {
            host.client.get(&helper).unwrap().status.is_some()
        });
        list(&host, &view, cx);
        view.update_in(cx, |app, window, cx| {
            let pane = app.current_pane(cx).unwrap().id.clone();
            let mut tab = PaneTab::new(PaneTabKind::Pi, "Reviewer");
            tab.terminal_id = Some("helper".to_owned());
            app.add_tab(&pane, tab, window, cx);
        });

        let request = ArchiveRequest::new(false, true, now_ms());
        ask(&host, &asking, request, &view, cx);
        let ArchiveVerdict::Unconfirmed { busy_tabs, uncommitted_changes, .. } =
            answer(&host, &asking, request, cx)
        else {
            panic!("three tabs are busy");
        };
        assert!(!uncommitted_changes);
        assert_eq!(
            busy_tabs,
            [
                BusyTab::new(
                    "Reviewer",
                    Some("helper".to_owned()),
                    "waiting for the user's answer"
                ),
                BusyTab::new("Server", None, "running a script"),
                BusyTab::new("notes.txt", None, "holding unsaved changes"),
            ]
        );
        assert!(Path::new(&worktree).exists());

        // Told of all three, it can confirm all three.
        let confirmed = ArchiveRequest::new(true, false, now_ms());
        ask(&host, &asking, confirmed, &view, cx);
        eventually(cx, "the worktree is archived", |_| !Path::new(&worktree).exists());
    }

    #[gpui_kit::test]
    fn what_cannot_be_archived_or_is_no_longer_asked_for_stays(cx: &mut TestAppContext) {
        let Some(host) = ScratchHost::start("archive-refused") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = add_second_worktree(&scratch, "outer", &view, cx);
        connect(&host, &view, cx);
        let start = |id: &str, folder: &str| {
            terminal(&host.client, id, "claude", folder, agent_that_is("working"))
        };
        let (own, outer) = (start("own", &scratch.worktree), start("outer", &worktree));
        list(&host, &view, cx);
        let confirmed = ArchiveRequest::new(true, true, now_ms());
        let why = |verdict| match verdict {
            ArchiveVerdict::Refused { reason } => reason,
            other => panic!("refused, not {other:?}"),
        };

        ask(&host, &own, confirmed, &view, cx);
        let reason = why(answer(&host, &own, confirmed, cx));
        assert!(reason.contains("repository's own folder"), "{reason}");

        // Whether anything would be lost cannot be told, which it is told of
        // before it can agree to that.
        let broken = add_second_worktree(&scratch, "broken", &view, cx);
        let in_broken = start("in-broken", &broken);
        list(&host, &view, cx);
        std::fs::write(Path::new(&broken).join(".git"), "not a git file\n").unwrap();
        let first = ArchiveRequest::new(true, true, now_ms());
        ask(&host, &in_broken, first, &view, cx);
        let verdict = answer(&host, &in_broken, first, cx);
        let ArchiveVerdict::Unconfirmed { uncommitted_changes: true, changes_unknown, .. } =
            verdict
        else {
            panic!("there may be changes, not {verdict:?}");
        };
        assert!(changes_unknown.is_some());
        assert!(Path::new(&broken).exists() && live(&host, &in_broken));

        // Too old: left in the label from before the app was opened.
        let old = ArchiveRequest::new(true, true, now_ms() - 60_000);
        ask(&host, &outer, old, &view, cx);
        // Taken back before the app got to it.
        let withdrawn = ArchiveRequest::new(true, true, now_ms());
        raise(&outer, withdrawn, &view, cx);
        std::thread::sleep(Duration::from_millis(300));
        cx.run_until_parked();
        assert!(Path::new(&worktree).exists() && live(&host, &outer));
        assert!(!host.client.get(&outer).unwrap().labels.contains_key(labels::ARCHIVE_ANSWER));

        // Removing its folder would remove the worktree inside it.
        let inner = Path::new(&worktree).join("inner").to_string_lossy().into_owned();
        git(&scratch.repo, &["worktree", "add", "-q", "-b", "inner", &inner]);
        view.update(cx, |app, cx| app.core.update(cx, |core, cx| core.refresh_worktrees(cx)));
        eventually(cx, "the inner worktree is listed", |cx| listed(&view, &inner, cx));
        let nested = ArchiveRequest::new(true, true, now_ms());
        ask(&host, &outer, nested, &view, cx);
        let reason = why(answer(&host, &outer, nested, cx));
        assert!(reason.contains("holds other worktrees (inner)"), "{reason}");
        assert!(Path::new(&inner).exists());
    }
    #[gpui_kit::test]
    fn only_the_archived_worktrees_own_terminals_end(cx: &mut TestAppContext) {
        let Some(host) = ScratchHost::start("archive-own") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = add_second_worktree(&scratch, "reused", &view, cx);
        let unopened = add_second_worktree(&scratch, "unopened", &view, cx);
        connect(&host, &view, cx);
        let start = |id: &str, folder: &str| {
            terminal(&host.client, id, "claude", folder, agent_that_is("working"))
        };
        // Two with one id, of which the app keeps the later.
        let twin = start("twin", &scratch.worktree);
        let own_twin = start("twin", &worktree);
        // These were started when their worktrees had the path this one has
        // now: a rename leaves the label as it was, and moves the tab.
        let moved = start("moved", &worktree);
        let moved_unopened = start("moved-unopened", &worktree);
        let asking = start("asking", &worktree);
        // A tab in a host's folder has the id of a terminal here.
        let far = start("far", &worktree);
        view.update_in(cx, |app, window, cx| {
            let tab = |id: &str| PaneTab {
                terminal_id: Some(id.to_owned()),
                ..PaneTab::new(PaneTabKind::Claude, "Moved")
            };
            let far = PaneNode::Leaf(Pane::new(Some(tab("far"))));
            app.core.update(cx, |core, _| {
                let session = core.session.as_mut().unwrap();
                session.save_pane_state("ssh://box/home/me/app", far.to_state());
            });
            for (path, id) in [(&unopened, "moved-unopened"), (&scratch.worktree, "moved")] {
                app.select_worktree(path, window, cx);
                let pane = app.current_pane(cx).unwrap().id.clone();
                app.add_tab(&pane, tab(id), window, cx);
            }
            app.core.update(cx, |core, cx| {
                core.save_tree(&unopened, cx);
                core.trees.remove(&unopened);
            });
        });

        // Asked for while the app was not listening: the list tells it.
        let request = ArchiveRequest::new(false, false, now_ms());
        let label = |request| BTreeMap::from([(labels::ARCHIVE.to_owned(), to_label(&request))]);
        host.client.label(&asking, &label(request)).unwrap();
        list(&host, &view, cx);
        let ArchiveVerdict::Unconfirmed { busy_tabs, .. } = answer(&host, &asking, request, cx)
        else {
            panic!("two tabs are busy");
        };
        let busy: Vec<_> = busy_tabs.iter().filter_map(|tab| tab.agent_id.as_deref()).collect();
        assert_eq!(busy, ["far", "twin"]);

        // Started again, the app knows nothing of having answered. What it
        // said stands, though nothing is in the way of this request now.
        let answered = ArchiveRequest::new(true, true, now_ms());
        let said = ArchiveAnswer {
            id: answered.id,
            verdict: ArchiveVerdict::Refused { reason: "not now.".to_owned() },
        };
        let mut both = label(answered);
        both.insert(labels::ARCHIVE_ANSWER.to_owned(), to_label(&said));
        host.client.label(&asking, &both).unwrap();
        list(&host, &view, cx);
        std::thread::sleep(Duration::from_millis(300));
        cx.run_until_parked();
        assert!(Path::new(&worktree).exists() && live(&host, &asking));
        take_off_answer(&host, &asking);

        // The tab of `moved` has started another by now. The one before could be in
        // either worktree, so it is told of, and goes on all the same.
        eventually(cx, "the tab has one of its own", |cx| {
            list(&host, &view, cx);
            view.read_with(cx, |app, cx| app.core.read(cx).hosted["moved"].address != moved)
        });
        let request = ArchiveRequest::new(true, false, now_ms());
        ask(&host, &asking, request, &view, cx);
        let ArchiveVerdict::Unconfirmed { busy_tabs, .. } = answer(&host, &asking, request, cx)
        else {
            panic!("it was not told of before");
        };
        let busy: Vec<_> = busy_tabs.iter().filter_map(|tab| tab.agent_id.as_deref()).collect();
        assert_eq!(busy, ["moved"]);

        let request = ArchiveRequest::new(true, false, now_ms());
        ask(&host, &asking, request, &view, cx);
        eventually(cx, "the worktree is archived and its terminals end", |_| {
            !Path::new(&worktree).exists()
                && [&asking, &own_twin, &far].iter().all(|address| !live(&host, address))
        });
        for other in [&twin, &moved, &moved_unopened] {
            assert!(live(&host, other), "another worktree's goes on");
        }
    }

    #[gpui_kit::test]
    fn archive_worktree_hides_git_sign_ins_and_tokens_in_label_and_note(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt;
        use tempest_core::config::Paths;

        let Some(host) = ScratchHost::start("archive-redact") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = add_second_worktree(&scratch, "secret-err", &view, cx);
        connect(&host, &view, cx);
        let asking =
            terminal(&host.client, "asking", "claude", &worktree, agent_that_is("working"));
        list(&host, &view, cx);

        let root = scratch._dir.path().canonicalize().unwrap();
        let run_tool_call = |view: &Entity<AppView>,
                             cx: &mut VisualTestContext,
                             host: &ScratchHost,
                             asking: &str,
                             worktree: &str,
                             config: &Path| {
            let client = host.client.clone();
            let paths = Paths::new(config);
            let caller = Caller {
                agent_id: Some("asking".to_owned()),
                worktree_path: Some(worktree.to_owned()),
                cwd: worktree.to_owned(),
                hc_terminal: Some(asking.to_owned()),
                host: None,
            };
            let tool_handle = std::thread::spawn(move || {
                Control::new(client, paths, caller).archive_worktree(false, false)
            });
            // Wait for `Control::archive_worktree` to set `tempest.archive`,
            // then deliver that label event to the app.
            let mut seen_request = None;
            eventually(cx, "archive_worktree sets the request label", |_| {
                let labels = host.client.get(asking).unwrap().labels;
                seen_request =
                    labels.get(labels::ARCHIVE).and_then(|raw| from_label::<ArchiveRequest>(raw));
                seen_request.is_some()
            });
            let request = seen_request.unwrap();
            raise(asking, request, view, cx);
            // Pump the app until `Control::archive_worktree` receives the answer.
            eventually(cx, "archive_worktree finishes", |_| tool_handle.is_finished());
            tool_handle.join().unwrap().unwrap()
        };

        // 1. Broken included Git config whose path contains a URL sign-in
        //    (the TEM-151 + TEM-182 scenario).
        let broken_dir = root.join("https:").join("build:s3cret@forge.test");
        std::fs::create_dir_all(&broken_dir).unwrap();
        let broken_cfg = broken_dir.join("config");
        std::fs::write(&broken_cfg, "[broken\nnot valid\n").unwrap();
        let git_config = scratch.repo.join(".git/config");
        let original_config = std::fs::read_to_string(&git_config).unwrap();
        std::fs::write(
            &git_config,
            format!("{original_config}\n[include]\n\tpath = {}\n", broken_cfg.display()),
        )
        .unwrap();

        // First inspect the raw `tempest.archive-answer` label written on the terminal.
        let clear_request = |host: &ScratchHost, address: &str| {
            let none = BTreeMap::from([(labels::ARCHIVE.to_owned(), String::new())]);
            host.client.label(address, &none).unwrap();
        };
        let req1 = ArchiveRequest::new(false, false, now_ms());
        ask(&host, &asking, req1, &view, cx);
        let verdict1 = unread_answer(&host, &asking, req1, cx);
        let raw_label1 = host.client.get(&asking).unwrap().labels[labels::ARCHIVE_ANSWER].clone();
        take_off_answer(&host, &asking);
        clear_request(&host, &asking);
        assert!(
            matches!(
                verdict1,
                ArchiveVerdict::Unconfirmed {
                    uncommitted_changes: true,
                    changes_unknown: Some(_),
                    ..
                }
            ),
            "{verdict1:?}"
        );
        for leaked in ["s3cret", "build:"] {
            assert!(!raw_label1.contains(leaked), "label leaked {leaked:?}: {raw_label1}");
        }
        assert!(raw_label1.contains("…@forge.test"), "{raw_label1}");

        // Next run the real `Control::archive_worktree` path and inspect its note.
        let res1 = run_tool_call(&view, cx, &host, &asking, &worktree, &scratch.config);
        assert!(!res1.archiving && res1.uncommitted_changes);
        for leaked in ["s3cret", "build:"] {
            assert!(!res1.note.contains(leaked), "note leaked {leaked:?}: {}", res1.note);
        }
        assert!(res1.note.contains("could not be told"), "{}", res1.note);
        assert!(res1.note.contains("…@forge.test"), "{}", res1.note);

        // Restore valid git config before testing the git wrapper scenario.
        std::fs::write(&git_config, original_config).unwrap();

        // 2. Wrapper around `git` that prints a non-address Bearer token, an
        //    env secret, and a long line ending in a URL sign-in past 300 chars
        //    when checking uncommitted changes.
        let real_git = tempest_core::config::PathResolver::default().resolve("git", None).unwrap();
        let wrapper = root.join("git-wrapper.sh");
        let pad = "a".repeat(290);
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\n\
                 case \"$*\" in\n\
                   *\"status --porcelain\"*|*\"rev-parse --absolute-git-dir\"*)\n\
                     printf '%s\\n' \
                       'fatal: authentication failed: Bearer sample-value' \
                       'GITHUB_TOKEN=tok-secret-99' \
                       '{pad} https://wrapuser:wrappass@forge.test/repo' >&2\n\
                     exit 128\n\
                     ;;\n\
                 esac\n\
                 exec '{}' \"$@\"\n",
                real_git.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        view.update(cx, |app, cx| {
            app.change_config(
                |c| {
                    c.git_path = Some(wrapper.to_string_lossy().into_owned());
                },
                cx,
            );
        });
        eventually(cx, "git wrapper config saved", |cx| {
            view.read_with(cx, |app, cx| !app.core.read(cx).saving_config)
        });
        let reloaded = tempest_core::worktree::WorktreeManager::load(
            Paths::new(&scratch.config),
            tempest_core::config::PathResolver::default(),
            &|_| false,
        );
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.manager = Some(std::sync::Arc::new(parking_lot::Mutex::new(reloaded)));
            });
        });

        let req2 = ArchiveRequest::new(false, false, now_ms());
        ask(&host, &asking, req2, &view, cx);
        let verdict2 = unread_answer(&host, &asking, req2, cx);
        let raw_label2 = host.client.get(&asking).unwrap().labels[labels::ARCHIVE_ANSWER].clone();
        take_off_answer(&host, &asking);
        clear_request(&host, &asking);
        assert!(
            matches!(
                verdict2,
                ArchiveVerdict::Unconfirmed {
                    uncommitted_changes: true,
                    changes_unknown: Some(_),
                    ..
                }
            ),
            "{verdict2:?}"
        );
        for leaked in ["sample-value", "tok-secret-99", "wrapuser", "wrappass"] {
            assert!(!raw_label2.contains(leaked), "label leaked {leaked:?}: {raw_label2}");
        }
        assert!(raw_label2.contains("Bearer …"), "{raw_label2}");

        let res2 = run_tool_call(&view, cx, &host, &asking, &worktree, &scratch.config);
        assert!(!res2.archiving && res2.uncommitted_changes);
        for leaked in ["sample-value", "tok-secret-99", "wrapuser", "wrappass"] {
            assert!(!res2.note.contains(leaked), "note leaked {leaked:?}: {}", res2.note);
        }
        assert!(res2.note.contains("could not be told"), "{}", res2.note);
        assert!(res2.note.contains("Bearer …"), "{}", res2.note);
        assert!(Path::new(&worktree).exists() && live(&host, &asking));

        // 3. An unfinished escape sequence in one nested worktree name must not
        //    erase later blocking worktree names or the recovery instruction.
        let inner_refusal = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                let repo_id = core.repos[0].id.clone();
                let list = core.worktrees.get_mut(&repo_id).unwrap();
                let template = list.iter().find(|wt| wt.path == worktree).unwrap().clone();
                let mut first = template.clone();
                first.id = "nested-1".to_owned();
                first.name = "first\x1b]0;".to_owned();
                first.path = format!("{worktree}/first");
                let mut second = template.clone();
                second.id = "nested-2".to_owned();
                second.name = "second".to_owned();
                second.path = format!("{worktree}/second");
                let mut third = template.clone();
                third.id = "nested-3".to_owned();
                third.name = "https://build:privatepass\nPASSWORD=abc@forge.test".to_owned();
                third.path = format!("{worktree}/third");
                let mut fourth = template.clone();
                fourth.id = "nested-4".to_owned();
                fourth.name =
                    "Deploy https://forge.test/repo PASSWORD=ops@private-suffix".to_owned();
                fourth.path = format!("{worktree}/fourth");
                let mut fifth = template;
                fifth.id = "nested-5".to_owned();
                fifth.name =
                    "draft plum-4827 https://forge.test/repo?x=1\nPASSWORD=plum-4827".to_owned();
                fifth.path = format!("{worktree}/fifth");
                list.push(first);
                list.push(second);
                list.push(third);
                list.push(fourth);
                list.push(fifth);
                ArchiveVerdict::refused(core.archivable_worktree_of("asking").unwrap_err())
            })
        });
        let ArchiveVerdict::Refused { reason } = inner_refusal else {
            panic!("expected Refused, got {inner_refusal:?}");
        };
        for secret in ["privatepass", "private-suffix", "plum-4827"] {
            assert!(!reason.contains(secret), "leaked {secret:?} in {reason}");
        }
        assert!(reason.starts_with("it holds other worktrees (first, second, "), "{reason}");
        assert!(reason.ends_with("Those have to be archived first."), "{reason}");
    }
}
