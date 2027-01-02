//! Scripts, and the Run pane their output shows in: a panel under the
//! worktree's panes with a tab for each script that was started.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui_kit::component::input::InputState;
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, Entity, SharedString, Task, WeakEntity, Window, div, px};
use tempest_core::config::RepoSettings;
use tempest_core::scripts::{self, BuildFiles, Launch};
use tempest_core::types::ScriptOutputBehavior;
use tempest_core::worktree::SourceRepo;
use tempest_term::hosted::{OpenSpec, PreLaunchLock, SessionHost};

use crate::host_fs::HostFs;
use tempest_core::usage;
use tempest_term::{SpawnOptions, TermSize, Terminal};

use super::AppView;
use super::core::AppCore;
use super::dialogs::Dialog;
use super::layout::RunPaneLayout;
use crate::palette::{FileList, ScriptChoice};
use crate::terminal_view::{TerminalView, TerminalViewEvent};
use crate::theme;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::{Icon, Sizable};

/// What herdr-core's `kind` label says of a script's terminal on another
/// machine. Such a terminal belongs to its Run pane tab, never to a pane:
/// it is not adopted as a stray, and one left from an earlier run of the
/// app is ended.
pub(crate) const RUN_KIND: &str = tempest_term::hosted::RUN_KIND;

/// Why a script cannot be run on another machine.
const NO_CORE: &str =
    "A script on another machine needs herdr-core (hc), which is not running here.";

/// The machine a script on a host was started for, as it was when it was
/// started: a run, or a run started again, never goes to another machine
/// that has since taken the name (an ssh alias pointed elsewhere).
#[derive(Clone, Debug)]
pub(super) struct HostBinding {
    machine: String,
    target: String,
    machine_id: Option<String>,
}

/// One run of a script on a host, and what ends it whether or not it has
/// started there yet. Its launch passes a gate that ending it also takes,
/// so that a run is either ended once it is there or never started.
#[derive(Clone)]
pub(super) struct HostRun {
    binding: HostBinding,
    /// Set when it is to end; a launch that has not begun is refused.
    cancelled: Arc<AtomicBool>,
    /// Set as its launch goes ahead.
    started: Arc<AtomicBool>,
    gate: Arc<LaunchGate>,
}

/// Held while a run is created on its machine, and while one is ended.
#[derive(Default)]
struct LaunchGate {
    busy: std::sync::Mutex<bool>,
    freed: std::sync::Condvar,
}

struct GatePass(Arc<LaunchGate>);

impl LaunchGate {
    fn enter(self: &Arc<Self>) -> GatePass {
        let mut busy = self.busy.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        while *busy {
            busy = self.freed.wait(busy).unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        *busy = true;
        GatePass(self.clone())
    }
}

impl Drop for GatePass {
    fn drop(&mut self) {
        *self.0.busy.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = false;
        self.0.freed.notify_all();
    }
}

impl HostRun {
    fn new(binding: HostBinding) -> Self {
        Self { binding, cancelled: Arc::default(), started: Arc::default(), gate: Arc::default() }
    }

    /// Passed by the launch just before it creates the terminal there, and
    /// held until herdr-core has it: refused once the run is to end.
    fn pre_launch_lock(&self) -> PreLaunchLock {
        let run = self.clone();
        PreLaunchLock(Arc::new(move || {
            let pass = run.gate.enter();
            if run.cancelled.load(Ordering::SeqCst) {
                return Err("The script was stopped before it started.".to_owned());
            }
            run.started.store(true, Ordering::SeqCst);
            Ok(Box::new(pass) as Box<dyn std::any::Any + Send>)
        }))
    }

    /// End it, blocking. A launch still on its way never starts; one that
    /// has is ended on its machine, which must be reached as the machine
    /// it was started on. An error when it cannot be known to have ended.
    fn end(&self, host: &SessionHost, worktree: &str, terminal_id: &str) -> Result<(), String> {
        self.cancelled.store(true, Ordering::SeqCst);
        let _pass = self.gate.enter();
        if !self.started.load(Ordering::SeqCst) {
            return Ok(());
        }
        end_on_host(host, &self.binding.machine, Some(&self.binding), worktree, terminal_id)
    }
}

/// End a script's terminal on a machine, blocking: only while that machine
/// is connected (and is the one bound, when there is a binding), so that
/// "ended" is never said of one that could not be asked.
fn end_on_host(
    host: &SessionHost,
    machine: &str,
    binding: Option<&HostBinding>,
    worktree: &str,
    terminal_id: &str,
) -> Result<(), String> {
    let machines = host.client().machines().map_err(|error| error.to_string())?;
    let reached = machines.iter().any(|known| {
        known.name == machine
            && known.is_connected()
            && binding.is_none_or(|bound| {
                known.target == bound.target
                    && bound.machine_id.as_ref().is_none_or(|id| known.id == *id)
            })
    });
    if !reached {
        return Err(format!("{machine} is out of reach"));
    }
    host.close_on(terminal_id, Some(machine), Some(worktree)).map_err(|error| error.to_string())
}

/// End each run (blocking); the first reason one could not be.
pub(super) fn end_runs(host: &SessionHost, runs: &[RunToEnd]) -> Result<(), String> {
    let mut outcome = Ok(());
    for (worktree, terminal_id, run) in runs {
        let ended = match run {
            Some(run) => run.end(host, worktree, terminal_id),
            None => tempest_core::hosts::parse_host_path(worktree)
                .map_or(Ok(()), |(machine, _)| {
                    end_on_host(host, machine, None, worktree, terminal_id)
                }),
        };
        if outcome.is_ok() {
            outcome = ended;
        }
    }
    outcome
}

/// Let go of a terminal off the main thread: for one on a host, that
/// closes its stream to herdr-core, which may wait on the socket.
fn release_in_background(view: &Entity<TerminalView>, cx: &mut Context<AppCore>) {
    let terminal = view.read(cx).terminal().clone();
    cx.background_executor().spawn(async move { terminal.kill() }).detach();
}

/// A script's run to end: its worktree, its terminal, and its [`HostRun`]
/// when this app started it (none for one left from an earlier run).
pub(super) type RunToEnd = (String, String, Option<HostRun>);

/// The height of the Run pane until its top edge is dragged: tempest2's default.
const HEIGHT: f32 = 280.;
/// How small and how large it can be dragged.
const MIN_HEIGHT: f32 = 80.;
const MAX_HEIGHT: f32 = 900.;

/// One script that was started.
pub(super) struct RunTab {
    id: String,
    /// Identifies this run's terminal to the attention system (fresh on every
    /// launch and restart so banners never collide with an earlier run).
    terminal_id: String,
    label: String,
    /// What it was started with, to start it again.
    launch: Launch,
    view: Entity<TerminalView>,
    /// For a script on a host: what ends this run there.
    host_run: Option<HostRun>,
    /// How the Run pane behaves when this script starts and completes.
    output_behavior: ScriptOutputBehavior,
    /// Whether starting this tab opened a previously hidden Run pane.
    opened_pane: bool,
    /// Set when the user explicitly clicked Stop on this tab.
    stop_requested: bool,
    /// Set when the terminal failed to spawn so the following `Exited(None)`
    /// does not post a second failure notification.
    spawn_failed: bool,
}

/// A worktree's Run pane.
#[derive(Default)]
pub(super) struct RunPane {
    tabs: Vec<RunTab>,
    active: Option<String>,
    visible: bool,
    /// Set once the pane has been resized.
    height: Option<f32>,
}

/// The scripts a worktree offers: the repository's own, then those its
/// build files declare, less any the repository has turned off or hidden.
/// Reads the build files, here or over herdr-core for a folder on another
/// machine: call it off the main thread.
pub(super) fn gather_scripts(
    settings: &RepoSettings,
    root: &str,
    host: Option<&SessionHost>,
) -> Vec<ScriptChoice> {
    let files = match tempest_core::hosts::parse_host_path(root) {
        // Without herdr-core, or out of reach: the repository's own only.
        Some((machine, there)) => host
            .and_then(|host| HostFs::new(host.client().clone(), machine).build_files(there).ok())
            .unwrap_or_default(),
        None => BuildFiles::read_local(std::path::Path::new(root)),
    };
    gather_scripts_from(settings, &files)
}

/// [`gather_scripts`], from build files already read.
pub(super) fn gather_scripts_from(
    settings: &RepoSettings,
    files: &BuildFiles,
) -> Vec<ScriptChoice> {
    let mut choices: Vec<ScriptChoice> = settings
        .custom_scripts
        .iter()
        .flatten()
        .cloned()
        .map(|script| {
            let output_behavior = script.effective_output_behavior();
            ScriptChoice {
                source: "Custom",
                name: script.name,
                script: Some(script.script).filter(|text| !text.is_empty()),
                script_path: script.script_path,
                parameters: script.parameters.unwrap_or_default(),
                output_behavior,
            }
        })
        .collect();
    let offered = |off: Option<bool>, hidden: &Option<Vec<String>>, found: Vec<scripts::Script>| {
        let hidden = hidden.clone().unwrap_or_default();
        found
            .into_iter()
            .filter(|script| off != Some(true) && !hidden.contains(&script.name))
            .collect::<Vec<_>>()
    };
    let declared = [
        (
            "package.json",
            offered(
                settings.disable_package_scripts,
                &settings.hidden_package_scripts,
                scripts::package_scripts_in(files),
            ),
        ),
        (
            "Maven",
            offered(
                settings.disable_maven_scripts,
                &settings.hidden_maven_scripts,
                scripts::maven_scripts_in(files),
            ),
        ),
        (
            "Gradle",
            offered(
                settings.disable_gradle_scripts,
                &settings.hidden_gradle_scripts,
                scripts::gradle_scripts_in(files),
            ),
        ),
        (
            "Justfile",
            offered(
                settings.disable_just_scripts,
                &settings.hidden_just_scripts,
                scripts::just_scripts_in(files),
            ),
        ),
    ];
    for (source, found) in declared {
        choices.extend(found.into_iter().map(|script| ScriptChoice {
            source,
            name: script.name,
            script: Some(script.command),
            script_path: None,
            parameters: Vec::new(),
            output_behavior: ScriptOutputBehavior::KeepOpen,
        }));
    }
    choices
}

/// The toolbar's Run menu: a worktree's scripts, by where they are
/// declared, then Manage Scripts… for the repository whose settings they
/// come from, when there is one.
pub(super) fn scripts_button(
    id: &'static str,
    scripts: Arc<Vec<ScriptChoice>>,
    view: &WeakEntity<AppView>,
    path: &str,
    repo: Option<SourceRepo>,
) -> impl IntoElement {
    let (scripts_view, scripts_path, refresh_view) = (view.clone(), path.to_owned(), view.clone());
    Button::new(id)
        .ghost()
        .xsmall()
        .icon(Icon::new(IconName::Play).text_color(theme::green()))
        .label("Run")
        .dropdown_caret(true)
        .dropdown_menu(move |mut menu, _, _| {
            let mut source = None;
            for script in scripts.iter() {
                if source.is_some_and(|last| last != script.source) {
                    menu = menu.separator();
                }
                source = Some(script.source);
                let (view, path, script) =
                    (scripts_view.clone(), scripts_path.clone(), script.clone());
                menu = menu.item(PopupMenuItem::new(script.name.clone()).on_click(
                    move |_, window, cx| {
                        let (view, path, script) = (view.clone(), path.clone(), script.clone());
                        window.defer(cx, move |window, cx| {
                            let _ = view
                                .update(cx, |this, cx| this.run_script(path, script, window, cx));
                        });
                    },
                ));
            }
            let Some(repo) = repo.clone() else {
                return menu;
            };
            if !scripts.is_empty() {
                menu = menu.separator();
            }
            let view = scripts_view.clone();
            menu.item(PopupMenuItem::new("Manage Scripts…").on_click(move |_, window, cx| {
                let (view, repo) = (view.clone(), repo.clone());
                window.defer(cx, move |window, cx| {
                    let _ = view.update(cx, |this, cx| this.open_manage_scripts(repo, window, cx));
                });
            }))
        })
        // Build files change: look again whenever the menu opens.
        .on_open_change(move |open, _, cx| {
            if *open {
                let _ = refresh_view.update(cx, |this, cx| this.refresh_scripts(cx));
            }
        })
}

impl AppCore {
    /// A worktree's repository settings, as they stand.
    pub(super) fn worktree_repo_settings(&self, worktree_path: &str) -> RepoSettings {
        // A folder on a host has the settings of the repository here that
        // it is the same project as, when it is linked to one.
        if tempest_core::hosts::is_host_path(worktree_path) {
            return self
                .host_folders
                .repo_of(worktree_path)
                .and_then(|repo| repo.local_repo.as_ref())
                .and_then(|local| self.repo_settings.get(local).cloned())
                .unwrap_or_default();
        }
        self.worktrees
            .values()
            .flatten()
            .find(|worktree| worktree.path == worktree_path)
            .and_then(|worktree| self.repo_settings.get(&worktree.repo_path).cloned())
            .unwrap_or_default()
    }

    /// Find the scripts of a worktree again, for the toolbar's menu. One search
    /// at a time for each worktree.
    pub(super) fn refresh_scripts_for(&mut self, root: String, cx: &mut Context<Self>) {
        if !self.scripts_loading.insert(root.clone()) {
            return;
        }
        let settings = self.worktree_repo_settings(&root);
        let host = self.host.clone();
        cx.spawn(async move |this, cx| {
            let at = root.clone();
            let choices = cx
                .background_executor()
                .spawn(async move { gather_scripts(&settings, &at, host.as_ref()) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.scripts_loading.remove(&root);
                this.scripts.insert(root, Arc::new(choices));
                cx.notify();
            });
        })
        .detach();
    }

    fn run_generation(&self, worktree: &str) -> u64 {
        self.run_generations.get(worktree).copied().unwrap_or(0)
    }

    /// A worktree has gone: its scripts end with it.
    pub(super) fn forget_run_pane(&mut self, worktree: &str, cx: &mut Context<Self>) {
        // Invalidate any in-flight `start_script` continuations for this path.
        *self.run_generations.entry(worktree.to_owned()).or_default() += 1;
        // Its Git or jj view too: a worktree made later at the same place
        // starts afresh.
        let views: Vec<_> = self.windows.iter().map(|w| w.view.clone()).collect();
        let wt = worktree.to_owned();
        cx.defer(move |cx| {
            for view in views {
                let _ = view.update(cx, |v, _| {
                    v.git_views.remove(&wt);
                    v.jj_views.remove(&wt);
                });
            }
        });
        let ending = self.host_runs(Some(worktree));
        let tabs = self.run_panes.remove(worktree).map(|pane| pane.tabs).unwrap_or_default();
        for tab in tabs.iter().filter(|tab| tab.host_run.is_some()) {
            release_in_background(&tab.view, cx);
        }
        let closed: Vec<String> = tabs.into_iter().map(|tab| tab.terminal_id).collect();
        self.end_host_runs(ending, cx).detach();
        self.scripts.remove(worktree);
        self.forget_terminals(&closed, cx);
    }

    /// Every live Run pane terminal id across all worktrees.
    pub(super) fn run_terminal_ids(&self) -> impl Iterator<Item = &str> {
        self.run_panes
            .values()
            .flat_map(|pane| pane.tabs.iter().map(|tab| tab.terminal_id.as_str()))
    }

    /// The scripts a worktree's Run pane is running: `(terminal_id, label)`.
    pub(super) fn running_scripts(&self, worktree: &str, cx: &App) -> Vec<(String, String)> {
        let tabs = self.run_panes.get(worktree).map(|pane| pane.tabs.as_slice());
        tabs.unwrap_or_default()
            .iter()
            .filter(|tab| !tab.spawn_failed && tab.view.read(cx).exit_code().is_none())
            .map(|tab| (tab.terminal_id.clone(), tab.label.clone()))
            .collect()
    }

    /// Every Run pane terminal: `(worktree_path, terminal_id, label)`.
    pub(super) fn run_terminals(&self) -> impl Iterator<Item = (&str, &str, &str)> {
        self.run_panes.iter().flat_map(|(path, pane)| {
            pane.tabs
                .iter()
                .map(move |tab| (path.as_str(), tab.terminal_id.as_str(), tab.label.as_str()))
        })
    }

    /// Where a Run pane terminal lives: `(worktree_path, run_tab_id)`.
    pub(super) fn locate_run_terminal(&self, terminal_id: &str) -> Option<(String, String)> {
        self.run_panes.iter().find_map(|(path, pane)| {
            let tab = pane.tabs.iter().find(|tab| tab.terminal_id == terminal_id)?;
            Some((path.clone(), tab.id.clone()))
        })
    }

    /// Notification subject for a Run pane terminal.
    pub(super) fn run_terminal_subject(
        &self,
        terminal_id: &str,
    ) -> Option<tempest_core::attention::Subject> {
        let (worktree_path, tab) = self.run_panes.iter().find_map(|(path, pane)| {
            let tab = pane.tabs.iter().find(|tab| tab.terminal_id == terminal_id)?;
            Some((path.as_str(), tab))
        })?;
        let worktree_name = self
            .worktrees
            .values()
            .flatten()
            .find(|ws| ws.path == worktree_path)
            .map(|worktree| worktree.label().to_owned())
            .or_else(|| {
                self.host_folders.find(worktree_path).map(|folder| folder.label().to_owned())
            });
        Some(tempest_core::attention::Subject {
            worktree_path: worktree_path.to_owned(),
            worktree_name,
            kind: "run".to_owned(),
            label: Some(tab.label.clone()),
            notify_on_complete: true,
        })
    }

    /// How tall a worktree's Run pane is.
    #[cfg(test)]
    pub(super) fn run_pane_height(&self, worktree: &str) -> f32 {
        self.run_panes.get(worktree).and_then(|pane| pane.height).unwrap_or(HEIGHT)
    }

    /// Plain text currently painted in the active tab of a worktree's Run pane.
    #[cfg(test)]
    pub(super) fn run_pane_output(&self, worktree: &str, cx: &gpui_kit::App) -> String {
        let Some(pane) = self.run_panes.get(worktree) else {
            return String::new();
        };
        let Some(tab) = pane.tabs.iter().find(|tab| Some(&tab.id) == pane.active.as_ref()) else {
            return String::new();
        };
        let snapshot = tab.view.read(cx).terminal().snapshot();
        snapshot.runs.iter().map(|run| run.text.as_str()).collect::<Vec<_>>().join(" ")
    }

    /// Which Run panes are showing and how tall, to be kept.
    pub(super) fn run_pane_layouts(&self) -> std::collections::BTreeMap<String, RunPaneLayout> {
        self.run_panes
            .iter()
            .filter(|(_, pane)| pane.visible || pane.height.is_some())
            .map(|(path, pane)| {
                (path.clone(), RunPaneLayout { visible: pane.visible, height: pane.height })
            })
            .collect()
    }

    /// Show the Run panes that were showing, at the heights they had.
    pub(super) fn restore_run_panes(
        &mut self,
        kept: &std::collections::BTreeMap<String, RunPaneLayout>,
    ) {
        for (path, layout) in kept {
            let pane = self.run_panes.entry(path.clone()).or_default();
            pane.visible = layout.visible;
            pane.height = layout
                .height
                .filter(|height| height.is_finite())
                .map(|height| height.clamp(MIN_HEIGHT, MAX_HEIGHT));
        }
    }

    pub(super) fn run_pane_visible(&self, worktree: &str) -> bool {
        self.run_panes.get(worktree).is_some_and(|pane| pane.visible)
    }

    /// Start a script in a new tab of the worktree's Run pane. Returns the
    /// new tab's id so callers (such as Test Run) can follow its status.
    pub(super) fn start_script(
        &mut self,
        worktree_path: String,
        choice: ScriptChoice,
        parameters: BTreeMap<String, String>,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        if tempest_core::hosts::is_host_path(&worktree_path) {
            return self.start_host_script(worktree_path, choice, parameters, cx);
        }
        let worktree =
            self.worktrees.values().flatten().find(|w| w.path == worktree_path).cloned()?;
        self.run_counter += 1;
        let id = format!("run-{}", self.run_counter);
        let tab_id = id.clone();
        let launch_gen = self.run_generation(&worktree.path);
        let manager = self.manager.clone();
        cx.spawn(async move |this, cx| {
            // The remotes and resolved PATH are fetched off the main thread.
            let repo_path = worktree.repo_path.clone();
            let (remotes, resolved_path) = cx
                .background_executor()
                .spawn(async move {
                    let remotes = manager
                        .map(|manager| manager.lock().remote_repos(&repo_path))
                        .unwrap_or_default();
                    let path = tempest_core::config::resolved_path().to_owned();
                    (remotes, path)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                // Cancelled before the PTY started.
                if this.cancelled_runs.remove(&id) {
                    return;
                }
                // Revalidate that the worktree was not forgotten/moved/removed
                // while remotes were loading.
                let still_exists = this.run_generation(&worktree.path) == launch_gen
                    && this
                        .worktrees
                        .values()
                        .flatten()
                        .any(|w| w.path == worktree.path && w.repo_path == worktree.repo_path);
                if !still_exists {
                    let message = format!("Worktree {} is no longer available", worktree.name);
                    this.notify_test_run_failed(&id, &message, cx);
                    this.notice.set(message);
                    return cx.notify();
                }
                let launch = scripts::launch(
                    &worktree.path,
                    &worktree.name,
                    &remotes,
                    choice.script.as_deref(),
                    choice.script_path.as_deref(),
                    &parameters,
                    &tempest_core::config::home_dir(),
                )
                .map(|launch| launch.with_default_path(&resolved_path));
                let Some(launch) = launch else {
                    let message = format!("{} has nothing to run", choice.name);
                    this.notify_test_run_failed(&id, &message, cx);
                    this.notice.set(message);
                    return cx.notify();
                };
                let terminal_id = format!("run-{}", uuid::Uuid::new_v4());
                // A script that cannot start says so in its tab.
                let Some(view) =
                    this.spawn_run_terminal(&worktree.path, &id, &terminal_id, &launch, None, cx)
                else {
                    return;
                };
                this.push_run_tab(
                    &worktree.path,
                    id,
                    terminal_id,
                    choice.name,
                    launch,
                    view,
                    None,
                    choice.output_behavior,
                    cx,
                );
            });
        })
        .detach();
        Some(tab_id)
    }

    /// [`Self::start_script`] for a folder on another machine: the script
    /// runs there, in a terminal herdr-core keeps on that machine, started
    /// through the user's login shell there.
    fn start_host_script(
        &mut self,
        worktree_path: String,
        choice: ScriptChoice,
        parameters: BTreeMap<String, String>,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        let (machine, there) = tempest_core::hosts::parse_host_path(&worktree_path)
            .map(|(machine, there)| (machine.to_owned(), there.to_owned()))?;
        let name = self.host_folders.find(&worktree_path)?.name.clone();
        self.run_counter += 1;
        let id = format!("run-{}", self.run_counter);
        let tab_id = id.clone();
        let Some(host) = self.host.clone() else {
            let message = NO_CORE.to_owned();
            self.notify_test_run_failed(&id, &message, cx);
            self.notice.set(message);
            cx.notify();
            return Some(tab_id);
        };
        // The machine as it is now: the run goes there or nowhere.
        let Some(target) = self.machine_target(&machine).map(str::to_owned) else {
            let message = format!("{machine} is no longer one of the hosts");
            self.notify_test_run_failed(&id, &message, cx);
            self.notice.set(message);
            cx.notify();
            return Some(tab_id);
        };
        let binding = HostBinding {
            machine: machine.clone(),
            target,
            machine_id: self.machine_id(&machine).map(str::to_owned),
        };
        let launch_gen = self.run_generation(&worktree_path);
        cx.spawn(async move |this, cx| {
            // Asked of the machine, off the main thread.
            let (remote, folder) = (machine.clone(), there.clone());
            let remotes = cx
                .background_executor()
                .spawn(
                    async move { HostFs::new(host.client().clone(), remote).remote_repos(&folder) },
                )
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.cancelled_runs.remove(&id) {
                    return;
                }
                let still_exists = this.run_generation(&worktree_path) == launch_gen
                    && this.host_folders.find(&worktree_path).is_some();
                if !still_exists {
                    let message = format!("{name} is no longer one of the folders");
                    this.notify_test_run_failed(&id, &message, cx);
                    this.notice.set(message);
                    return cx.notify();
                }
                let launch = scripts::host_launch(
                    &there,
                    &name,
                    &remotes,
                    choice.script.as_deref(),
                    choice.script_path.as_deref(),
                    &parameters,
                    &tempest_core::config::home_dir(),
                );
                let Some(launch) = launch else {
                    let message = format!("{} has nothing to run", choice.name);
                    this.notify_test_run_failed(&id, &message, cx);
                    this.notice.set(message);
                    return cx.notify();
                };
                let terminal_id = format!("run-{}", uuid::Uuid::new_v4());
                let host_run = HostRun::new(binding);
                let Some(view) = this.spawn_run_terminal(
                    &worktree_path,
                    &id,
                    &terminal_id,
                    &launch,
                    Some(&host_run),
                    cx,
                ) else {
                    let message = NO_CORE.to_owned();
                    this.notify_test_run_failed(&id, &message, cx);
                    this.notice.set(message);
                    return cx.notify();
                };
                this.push_run_tab(
                    &worktree_path,
                    id,
                    terminal_id,
                    choice.name,
                    launch,
                    view,
                    Some(host_run),
                    choice.output_behavior,
                    cx,
                );
            });
        })
        .detach();
        Some(tab_id)
    }

    /// End scripts that run on another machine: a terminal there is
    /// herdr-core's, and goes on when its view is dropped. Off the main
    /// thread; the task says why, when one could not be known to have ended.
    /// Nothing to do for a script here, which ends with its view.
    pub(super) fn end_host_runs(
        &self,
        runs: Vec<RunToEnd>,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), String>> {
        let runs: Vec<RunToEnd> = runs
            .into_iter()
            .filter(|(worktree, _, _)| tempest_core::hosts::is_host_path(worktree))
            .collect();
        if runs.is_empty() {
            return Task::ready(Ok(()));
        }
        let Some(host) = self.host.clone() else {
            // A launch on its way is still stopped.
            for run in runs.iter().filter_map(|(_, _, run)| run.as_ref()) {
                run.cancelled.store(true, Ordering::SeqCst);
            }
            return Task::ready(Err(NO_CORE.to_owned()));
        };
        cx.background_executor().spawn(async move { end_runs(&host, &runs) })
    }

    /// The scripts of the Run panes of a worktree (all of them with none),
    /// as [`Self::end_host_runs`] takes them.
    pub(super) fn host_runs(&self, worktree: Option<&str>) -> Vec<RunToEnd> {
        self.run_panes
            .iter()
            .filter(|(path, _)| tempest_core::hosts::is_host_path(path))
            .filter(|(path, _)| worktree.is_none_or(|wanted| wanted == path.as_str()))
            .flat_map(|(path, pane)| {
                pane.tabs
                    .iter()
                    .map(move |tab| (path.clone(), tab.terminal_id.clone(), tab.host_run.clone()))
            })
            .collect()
    }

    /// The scripts of every Run pane on `machine`.
    pub(super) fn host_runs_on(&self, machine: &str) -> Vec<RunToEnd> {
        self.host_runs(None)
            .into_iter()
            .filter(|(path, _, _)| {
                tempest_core::hosts::parse_host_path(path).is_some_and(|(on, _)| on == machine)
            })
            .collect()
    }

    /// End any script's terminal herdr-core keeps that no Run pane tab has:
    /// one left by an earlier run of the app, or whose ending could not
    /// reach its machine then. Asked at startup and whenever a machine
    /// connects; what is found is checked against the tabs as they are.
    pub(super) fn end_left_runs(&mut self, cx: &mut Context<Self>) {
        let Some(host) = self.host.clone() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let found = cx
                .background_executor()
                .spawn(async move {
                    let labels = BTreeMap::from([(
                        tempest_hc::labels::KIND.to_owned(),
                        RUN_KIND.to_owned(),
                    )]);
                    host.client().list_all(&labels).unwrap_or_default()
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let left: Vec<RunToEnd> =
                    found.into_iter().filter_map(|terminal| this.left_run(&terminal)).collect();
                this.end_host_runs(left, cx).detach();
            });
        })
        .detach();
    }

    /// A script's terminal no Run pane tab has, as one to end.
    pub(super) fn left_run(&self, terminal: &tempest_hc::HcTerminal) -> Option<RunToEnd> {
        let label = |key: &str| terminal.labels.get(key).cloned();
        if label(tempest_hc::labels::KIND).as_deref() != Some(RUN_KIND) {
            return None;
        }
        let id = label(tempest_hc::labels::TERMINAL)?;
        let worktree = label(tempest_hc::labels::WORKTREE)?;
        // Only on the machine it says it belongs to.
        let (machine, _) = tempest_core::hosts::parse_host_path(&worktree)?;
        if terminal.address.split('/').next() != Some(machine) {
            return None;
        }
        let owned = self.run_terminal_ids().any(|owned| owned == id);
        (!owned).then_some((worktree, id, None))
    }

    fn notify_test_run_started(&self, worktree: &str, tab_id: &str, cx: &mut Context<Self>) {
        let views: Vec<_> = self.windows.iter().map(|w| w.view.clone()).collect();
        let (worktree, tab_id) = (worktree.to_owned(), tab_id.to_owned());
        cx.defer(move |cx| {
            for view in views {
                let _ = view.update(cx, |v, cx| v.on_test_run_started(&worktree, &tab_id, cx));
            }
        });
    }

    fn notify_test_run_exited(&self, tab_id: &str, code: Option<u32>, cx: &mut Context<Self>) {
        let views: Vec<_> = self.windows.iter().map(|w| w.view.clone()).collect();
        let tab_id = tab_id.to_owned();
        cx.defer(move |cx| {
            for view in views {
                let _ = view.update(cx, |v, cx| v.on_test_run_exited(&tab_id, code, cx));
            }
        });
    }

    fn notify_test_run_failed(&self, tab_id: &str, message: &str, cx: &mut Context<Self>) {
        let views: Vec<_> = self.windows.iter().map(|w| w.view.clone()).collect();
        let (tab_id, message) = (tab_id.to_owned(), message.to_owned());
        cx.defer(move |cx| {
            for view in views {
                let _ = view.update(cx, |v, cx| v.on_test_run_failed(&tab_id, &message, cx));
            }
        });
    }

    /// Cancel a pending script launch before its Run tab is created.
    pub(super) fn cancel_pending_run(&mut self, tab_id: &str) {
        self.cancelled_runs.insert(tab_id.to_owned());
    }

    /// A terminal running a script. It belongs to the app: closing its tab,
    /// or the app, ends the script.
    fn spawn_run_terminal(
        &mut self,
        worktree: &str,
        tab_id: &str,
        terminal_id: &str,
        launch: &Launch,
        host_run: Option<&HostRun>,
        cx: &mut Context<Self>,
    ) -> Option<Entity<TerminalView>> {
        #[cfg(test)]
        let command = if self.live || self.test_zdotdir.is_some() {
            launch.command.clone()
        } else {
            super::test_shell_command(launch.command.clone())
        };
        #[cfg(not(test))]
        let command = launch.command.clone();
        #[cfg_attr(not(test), allow(unused_mut))]
        let mut env: Vec<(String, String)> = launch.env.clone().into_iter().collect();
        #[cfg(test)]
        if let Some(zdotdir) = &self.test_zdotdir {
            env.push(("ZDOTDIR".to_owned(), zdotdir.to_string_lossy().into_owned()));
        }
        let size = TermSize::new(120, 14);
        let view = if let Some((machine, _)) = tempest_core::hosts::parse_host_path(worktree) {
            // On another machine, in a terminal herdr-core keeps there: the
            // launch is already for that machine, as is, and goes to the
            // machine it was started for or nowhere.
            let host = self.host.clone()?;
            let run = host_run?;
            let mut env = launch.env.clone();
            for (key, value) in [
                ("TERM", "xterm-256color"),
                ("COLORTERM", "truecolor"),
                ("TERM_PROGRAM", "tempest"),
                ("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION")),
            ] {
                env.entry(key.to_owned()).or_insert_with(|| value.to_owned());
            }
            if let Some(socket) = crate::host_fs::agent_socket(machine) {
                env.insert(tempest_core::port_forward::agent::SSH_AUTH_SOCK.to_owned(), socket);
            }
            let spec = OpenSpec {
                terminal_id: terminal_id.to_owned(),
                command: launch.command.clone(),
                cwd: Some(launch.cwd.clone()),
                env,
                worktree: worktree.to_owned(),
                kind: RUN_KIND.to_owned(),
                labels: BTreeMap::new(),
                machine: Some(machine.to_owned()),
                restored: None,
                attach_only: false,
                expected_machine_id: run.binding.machine_id.clone(),
                expected_machine_target: Some(run.binding.target.clone()),
                launch_guard: None,
                pre_launch_lock: Some(run.pre_launch_lock()),
            };
            let (terminal, events) = host.open(spec, size);
            let machine = machine.to_owned();
            cx.new(|cx| TerminalView::new(terminal, events, cx).with_machine(Some(machine)))
        } else {
            let options = SpawnOptions {
                command,
                env,
                cwd: Some(PathBuf::from(&launch.cwd)),
                ..Default::default()
            };
            // Started off this thread; a tab closed by then starts nothing.
            let (terminal, events, pending) = Terminal::spawn_deferred(options, size);
            cx.background_executor().spawn(async move { pending.start() }).detach();
            cx.new(|cx| TerminalView::new(terminal, events, cx))
        };
        let (worktree, tab_id, terminal_id) =
            (worktree.to_owned(), tab_id.to_owned(), terminal_id.to_owned());
        cx.subscribe(&view, move |this, view, event: &TerminalViewEvent, cx| {
            let is_current = this.run_tab(&worktree, &tab_id).is_some_and(|tab| tab.view == view);
            if !is_current {
                return;
            }
            match event {
                // A key pressed after the script has ended closes its tab,
                // unless the tab has been given a new run since.
                TerminalViewEvent::CloseRequested => {
                    this.close_run_tab(&worktree, &tab_id, cx);
                }
                TerminalViewEvent::Notification { title, body } => {
                    this.terminal_notification(&terminal_id, title, body.as_deref(), cx);
                }
                TerminalViewEvent::SpawnFailed(message) => {
                    this.on_run_tab_spawn_failed(&worktree, &tab_id, &terminal_id, message, cx);
                }
                TerminalViewEvent::Exited(code) => {
                    this.on_run_tab_exited(&worktree, &tab_id, &terminal_id, *code, cx);
                }
                TerminalViewEvent::OpenUrl { url, in_pane: false } => cx.open_url(url),
                TerminalViewEvent::OpenUrl { url, in_pane: true } => {
                    this.open_terminal_url_in_tab(&worktree, None, url, cx);
                }
                TerminalViewEvent::OpenFile { file, builtin_only } => {
                    this.open_terminal_file_in_tab(
                        &worktree,
                        None,
                        file.clone(),
                        *builtin_only,
                        cx,
                    );
                }
                _ => {}
            }
        })
        .detach();
        Some(view)
    }

    #[allow(clippy::too_many_arguments)]
    fn push_run_tab(
        &mut self,
        worktree_path: &str,
        id: String,
        terminal_id: String,
        label: String,
        launch: Launch,
        view: Entity<TerminalView>,
        host_run: Option<HostRun>,
        output_behavior: ScriptOutputBehavior,
        cx: &mut Context<Self>,
    ) {
        let pane = self.run_panes.entry(worktree_path.to_owned()).or_default();
        let was_visible = pane.visible;
        let raise_pane = output_behavior != ScriptOutputBehavior::NotifyOnly;
        let opened_pane = match output_behavior {
            ScriptOutputBehavior::KeepOpen => {
                if was_visible {
                    for existing in &mut pane.tabs {
                        existing.opened_pane = false;
                    }
                }
                false
            }
            ScriptOutputBehavior::CloseOnComplete => {
                if !was_visible {
                    for existing in &mut pane.tabs {
                        existing.opened_pane = false;
                    }
                    true
                } else {
                    pane.tabs.iter().any(|existing| existing.opened_pane)
                }
            }
            ScriptOutputBehavior::NotifyOnly => false,
        };
        pane.tabs.push(RunTab {
            id: id.clone(),
            terminal_id,
            label,
            launch,
            view,
            host_run,
            output_behavior,
            opened_pane,
            stop_requested: false,
            spawn_failed: false,
        });
        if raise_pane {
            pane.active = Some(id.clone());
            pane.visible = true;
        } else if pane.active.is_none() {
            pane.active = Some(id.clone());
        }
        self.notify_test_run_started(worktree_path, &id, cx);
        if raise_pane {
            self.save_layout(cx);
        }
        cx.notify();
    }

    fn on_run_tab_exited(
        &mut self,
        worktree: &str,
        tab_id: &str,
        terminal_id: &str,
        code: Option<u32>,
        cx: &mut Context<Self>,
    ) {
        self.notify_test_run_exited(tab_id, code, cx);
        let Some((behavior, opened_pane, stop_requested, spawn_failed, was_active)) =
            self.run_panes.get(worktree).and_then(|pane| {
                let tab = pane.tabs.iter().find(|t| t.id == tab_id)?;
                Some((
                    tab.output_behavior,
                    tab.opened_pane,
                    tab.stop_requested,
                    tab.spawn_failed,
                    pane.active.as_deref() == Some(tab_id),
                ))
            })
        else {
            cx.notify();
            return;
        };
        match behavior {
            ScriptOutputBehavior::KeepOpen => {
                cx.notify();
            }
            ScriptOutputBehavior::CloseOnComplete => {
                if !stop_requested && code == Some(0) {
                    self.close_run_tab(worktree, tab_id, cx);
                    let hid_pane = self.run_panes.get_mut(worktree).is_some_and(|pane| {
                        let still_has_temp_tab = pane.tabs.iter().any(|tab| tab.opened_pane);
                        if pane.visible
                            && (pane.tabs.is_empty()
                                || (opened_pane && was_active && !still_has_temp_tab))
                        {
                            pane.visible = false;
                            true
                        } else {
                            false
                        }
                    });
                    if hid_pane {
                        self.save_layout(cx);
                        cx.notify();
                    }
                } else {
                    cx.notify();
                }
            }
            ScriptOutputBehavior::NotifyOnly => {
                if stop_requested || spawn_failed {
                    cx.notify();
                    return;
                }
                if code == Some(0) {
                    self.script_notification(terminal_id, "Completed", false, cx);
                    self.close_run_tab(worktree, tab_id, cx);
                } else {
                    let body = match code {
                        Some(code) => format!("Failed (exit {code})"),
                        None => "Script ended unexpectedly".to_owned(),
                    };
                    self.script_notification(terminal_id, &body, true, cx);
                    cx.notify();
                }
            }
        }
    }

    fn on_run_tab_spawn_failed(
        &mut self,
        worktree: &str,
        tab_id: &str,
        terminal_id: &str,
        message: &str,
        cx: &mut Context<Self>,
    ) {
        self.notify_test_run_failed(tab_id, message, cx);
        let notify = self
            .run_panes
            .get_mut(worktree)
            .and_then(|pane| pane.tabs.iter_mut().find(|tab| tab.id == tab_id))
            .is_some_and(|tab| {
                tab.spawn_failed = true;
                tab.output_behavior == ScriptOutputBehavior::NotifyOnly && !tab.stop_requested
            });
        if notify {
            self.script_notification(terminal_id, "Failed to start", true, cx);
        }
        cx.notify();
    }

    pub(super) fn run_tab(&self, worktree: &str, tab_id: &str) -> Option<&RunTab> {
        self.run_panes.get(worktree)?.tabs.iter().find(|tab| tab.id == tab_id)
    }

    /// Close a tab of the Run pane, ending its script.
    pub(super) fn close_run_tab(&mut self, worktree: &str, tab_id: &str, cx: &mut Context<Self>) {
        let Some(pane) = self.run_panes.get_mut(worktree) else {
            return;
        };
        let Some(at) = pane.tabs.iter().position(|tab| tab.id == tab_id) else {
            return;
        };
        let tab = pane.tabs.remove(at);
        if pane.active.as_deref() == Some(tab_id) {
            pane.active = pane.tabs.last().map(|tab| tab.id.clone());
        }
        // One left running there (its machine out of reach) is ended when
        // the machine is next connected.
        if tab.host_run.is_some() {
            release_in_background(&tab.view, cx);
        }
        let closed = vec![tab.terminal_id.clone()];
        self.end_host_runs(vec![(worktree.to_owned(), tab.terminal_id, tab.host_run)], cx).detach();
        self.forget_terminals(&closed, cx);
        cx.notify();
    }

    /// End a tab's script, leaving what it printed.
    pub(super) fn stop_run_tab(&mut self, worktree: &str, tab_id: &str, cx: &mut Context<Self>) {
        if let Some(tab) = self
            .run_panes
            .get_mut(worktree)
            .and_then(|pane| pane.tabs.iter_mut().find(|tab| tab.id == tab_id))
        {
            tab.stop_requested = true;
        }
        let Some(tab) = self.run_tab(worktree, tab_id) else {
            return;
        };
        if tab.host_run.is_some() {
            // Its view stays attached, to show what it printed and how it ended.
            let ending = vec![(worktree.to_owned(), tab.terminal_id.clone(), tab.host_run.clone())];
            let ended = self.end_host_runs(ending, cx);
            cx.spawn(async move |this, cx| {
                if let Err(why) = ended.await {
                    let _ = this.update(cx, |this, cx| {
                        this.notice.set(format!("Could not stop the script: {why}"));
                        cx.notify();
                    });
                }
            })
            .detach();
        } else {
            tab.view.read(cx).terminal().kill();
        }
    }

    /// Run a tab's script again, from the start.
    pub(super) fn restart_run_tab(&mut self, worktree: &str, tab_id: &str, cx: &mut Context<Self>) {
        let on_host = tempest_core::hosts::is_host_path(worktree);
        let exists = if on_host {
            self.host_folders.find(worktree).is_some()
        } else {
            self.worktrees.values().flatten().any(|w| w.path == worktree)
        };
        if !exists {
            self.notice.set("Worktree is no longer available".to_owned());
            cx.notify();
            return;
        }
        let Some((launch, old_terminal_id, host_run)) = self
            .run_tab(worktree, tab_id)
            .map(|tab| (tab.launch.clone(), tab.terminal_id.clone(), tab.host_run.clone()))
        else {
            return;
        };
        if on_host && self.host.is_none() {
            self.notice.set(NO_CORE.to_owned());
            cx.notify();
            return;
        }
        if let Some(tab) = self
            .run_panes
            .get_mut(worktree)
            .and_then(|pane| pane.tabs.iter_mut().find(|tab| tab.id == tab_id))
        {
            tab.stop_requested = true;
        }
        let Some(old_run) = host_run else {
            // The old run is asked to end before the new one starts, so that
            // a port or a lock it holds has the best chance of being free.
            if let Some(tab) = self.run_tab(worktree, tab_id) {
                tab.view.read(cx).terminal().kill();
            }
            return self.replace_run(worktree, tab_id, &old_terminal_id, &launch, None, cx);
        };
        // There, ending it is a call to the machine, which must answer that
        // it has ended before the new run starts: never two at once. The new
        // run goes to the machine the first was started on.
        let binding = old_run.binding.clone();
        let ending = vec![(worktree.to_owned(), old_terminal_id.clone(), Some(old_run))];
        let ended = self.end_host_runs(ending, cx);
        let (worktree, tab_id) = (worktree.to_owned(), tab_id.to_owned());
        cx.spawn(async move |this, cx| {
            let ended = ended.await;
            let _ = this.update(cx, |this, cx| match ended {
                Ok(()) => {
                    let run = HostRun::new(binding);
                    this.replace_run(&worktree, &tab_id, &old_terminal_id, &launch, Some(run), cx)
                }
                Err(why) => {
                    if let Some(tab) = this
                        .run_panes
                        .get_mut(&worktree)
                        .and_then(|pane| pane.tabs.iter_mut().find(|tab| tab.id == tab_id))
                        && tab.terminal_id == old_terminal_id
                    {
                        tab.stop_requested = false;
                    }
                    this.notice.set(format!("Could not restart the script: {why}"));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Give a Run pane tab a new run of `launch`, in place of the one whose
    /// terminal is `old_terminal_id` (when the tab still has that one).
    fn replace_run(
        &mut self,
        worktree: &str,
        tab_id: &str,
        old_terminal_id: &str,
        launch: &Launch,
        host_run: Option<HostRun>,
        cx: &mut Context<Self>,
    ) {
        let current =
            self.run_tab(worktree, tab_id).is_some_and(|tab| tab.terminal_id == old_terminal_id);
        if !current {
            return;
        }
        let terminal_id = format!("run-{}", uuid::Uuid::new_v4());
        let Some(view) =
            self.spawn_run_terminal(worktree, tab_id, &terminal_id, launch, host_run.as_ref(), cx)
        else {
            self.notice.set(NO_CORE.to_owned());
            return cx.notify();
        };
        let tab = self
            .run_panes
            .get_mut(worktree)
            .and_then(|pane| pane.tabs.iter_mut().find(|tab| tab.id == tab_id));
        if let Some(tab) = tab {
            // Dropping the old terminal ends the old run here; on a host it
            // has ended already, and its stream is let go of off this thread.
            let old = std::mem::replace(&mut tab.view, view);
            let on_host = tab.host_run.is_some();
            tab.terminal_id = terminal_id;
            tab.host_run = host_run;
            tab.stop_requested = false;
            tab.spawn_failed = false;
            if on_host {
                release_in_background(&old, cx);
            }
        }
        self.forget_terminals(&[old_terminal_id.to_owned()], cx);
        cx.notify();
    }

    /// Keep today's usage up to date: look once a minute, and fetch when
    /// what is known is five minutes old or from another day.
    pub(super) fn watch_usage(&mut self, cx: &mut Context<Self>) {
        let state_file = self.paths.ccusage_state_file();
        let perf_trace = self.perf_trace.clone();
        let task = cx.spawn(async move |this, cx| {
            let service = Arc::new(parking_lot::Mutex::new(None::<usage::Service>));
            let show = |this: &gpui_kit::WeakEntity<Self>, shown, cx: &mut gpui_kit::AsyncApp| {
                this.update(cx, |this, cx| {
                    if this.usage.as_ref() != Some(&shown) {
                        this.usage = Some(shown);
                        cx.notify();
                    }
                })
            };
            loop {
                // What is known is shown first: a fetch can take a minute.
                let known = {
                    let (service, state_file) = (service.clone(), state_file.clone());
                    cx.background_executor()
                        .spawn(async move {
                            let today = usage::today_string()?;
                            let mut slot = service.lock();
                            let service =
                                slot.get_or_insert_with(|| usage::Service::load(&state_file));
                            let due = service.is_due(&today, tempest_core::time::now_ms());
                            Some((
                                today.clone(),
                                due,
                                service.current(&today),
                                service.previous(&today),
                            ))
                        })
                        .await
                };
                if let Some((today, due, shown, previous)) = known {
                    if show(&this, shown, cx).is_err() {
                        break;
                    }
                    if due {
                        let service = service.clone();
                        let trace = perf_trace.clone();
                        let fetched = cx
                            .background_executor()
                            .spawn(async move {
                                trace.measure_sync("usage.refresh", None, || {
                                    // The lock is not held while ccusage runs.
                                    let resolver = tempest_core::config::PathResolver::default();
                                    let command = usage::ccusage_command(&resolver)?;
                                    let merged = usage::fetch(
                                        &|arguments| {
                                            usage::run_for_output(
                                                &command,
                                                arguments,
                                                resolver.search_path(),
                                            )
                                        },
                                        &today,
                                        previous.as_ref(),
                                    );
                                    let mut slot = service.lock();
                                    let service = slot.as_mut()?;
                                    service.store(&today, merged, tempest_core::time::now_ms());
                                    Some(service.current(&today))
                                })
                            })
                            .await;
                        if let Some(shown) = fetched
                            && show(&this, shown, cx).is_err()
                        {
                            break;
                        }
                    }
                }
                cx.background_executor().timer(std::time::Duration::from_secs(60)).await;
            }
        });
        self._tasks.push(task);
    }
}

impl AppView {
    /// Whether this window owns painting the Run pane for `worktree`.
    /// Delegates to `AppCore::window_for_worktree` (primary window if open,
    /// else one elected detached window) so rendering, visibility, and click-through
    /// agree on a single owner and a `TerminalView` is never painted in two windows.
    pub(super) fn owns_run_pane(&self, worktree: &str, cx: &gpui_kit::App) -> bool {
        self.core.read(cx).window_for_worktree(worktree).is_some_and(|w| w.id == self.window_id)
    }

    /// Find the scripts of the worktree in front again, for the toolbar's
    /// menu. One search at a time for each worktree.
    pub(super) fn refresh_scripts(&mut self, cx: &mut Context<Self>) {
        if let Some(root) = self.selected.clone() {
            self.core.update(cx, |core, cx| core.refresh_scripts_for(root, cx));
        }
    }

    /// Look for the scripts of a worktree seen for the first time.
    pub(super) fn ensure_scripts(&mut self, cx: &mut Context<Self>) {
        if let Some(path) = self.selected.clone()
            && !tempest_core::cloud_worktrees::is_cloud_path(&path)
            && !self.core.read(cx).scripts.contains_key(&path)
        {
            self.core.update(cx, |core, cx| core.refresh_scripts_for(path, cx));
        }
    }

    /// Show or hide the Run pane of the worktree in front.
    pub(super) fn toggle_run_pane(&mut self, cx: &mut Context<Self>) {
        if let Some(path) = self.selected.clone() {
            self.core.update(cx, |core, cx| {
                let pane = core.run_panes.entry(path).or_default();
                pane.visible = !pane.visible;
                for tab in &mut pane.tabs {
                    tab.opened_pane = false;
                }
                cx.notify();
            });
            self.save_layout(cx);
        }
    }

    /// Follow the pointer while the Run pane's top edge is being dragged.
    /// Returns whether it is.
    pub(super) fn drag_run_pane(
        &mut self,
        event: &gpui_kit::MouseMoveEvent,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(last) = self.run_pane_drag else {
            return false;
        };
        if event.pressed_button != Some(gpui_kit::MouseButton::Left) {
            self.run_pane_drag = None;
            return false;
        }
        if let Some(path) = self.selected.clone() {
            let delta = f32::from(event.position.y - last);
            let moved = self.core.update(cx, |core, cx| {
                if let Some(pane) = core.run_panes.get_mut(&path) {
                    // Dragging up makes the pane taller.
                    let height = pane.height.unwrap_or(HEIGHT) - delta;
                    pane.height = Some(height.clamp(MIN_HEIGHT, MAX_HEIGHT));
                    cx.notify();
                    true
                } else {
                    false
                }
            });
            if moved {
                self.run_pane_drag = Some(event.position.y);
            }
        }
        true
    }

    /// The Run pane terminal currently visible on screen in this window, if any.
    pub(super) fn visible_run_terminal(&self, cx: &gpui_kit::App) -> Option<String> {
        // PR Review and the Worktree Manager cover the Run pane.
        if self.is_window_covered() || self.has_blocking_overlay() {
            return None;
        }
        let path = self.selected.as_deref()?;
        if !self.owns_run_pane(path, cx) {
            return None;
        }
        let core = self.core.read(cx);
        let pane = core.run_panes.get(path).filter(|pane| pane.visible)?;
        pane.tabs
            .iter()
            .find(|tab| Some(&tab.id) == pane.active.as_ref())
            .map(|tab| tab.terminal_id.clone())
    }

    /// Bring a Run pane tab forward in its worktree (e.g. after clicking its
    /// OSC 9/99 notification banner).
    pub(super) fn reveal_run_tab(
        &mut self,
        worktree: &str,
        tab_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_pr_review_open(false, window, cx);
        self.set_pr_triage_open(false, window, cx);
        // Always dismiss covering overlays (Worktree Manager / Compare Agent Runs / Scheduled Work / menus)
        // even when we skip `select_worktree` to keep an elected detached window detached.
        self.managing = None;
        self.fan_out_view = None;
        self.scheduled_work = None;
        self.claude_cloud = None;
        self.change_reviews = None;
        self.architecture = None;
        self.file_menu = None;
        self.tab_menu = None;
        if self.selected.as_deref() != Some(worktree) {
            self.select_worktree(worktree, window, cx);
        }
        let (visibility_changed, focus_view) = self.core.update(cx, |core, cx| {
            let mut visibility_changed = false;
            let mut focus_view = None;
            if let Some(pane) = core.run_panes.get_mut(worktree) {
                visibility_changed = !pane.visible;
                pane.visible = true;
                pane.active = Some(tab_id.to_owned());
                focus_view =
                    pane.tabs.iter().find(|tab| tab.id == tab_id).map(|tab| tab.view.clone());
                cx.notify();
            }
            (visibility_changed, focus_view)
        });
        if let Some(view) = focus_view {
            view.read(cx).focus_handle().focus(window, cx);
            self.refocus = false;
        }
        if visibility_changed {
            self.save_layout(cx);
        }
        cx.notify();
    }

    /// "Run Script": the palette, choosing among the worktree's scripts,
    /// the repository's own and those its build files declare.
    pub(super) fn open_script_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.selected.clone() else {
            return;
        };
        let settings = self.core.read(cx).worktree_repo_settings(&root);
        let host = self.core.read(cx).host.clone();
        let list = FileList {
            root: root.clone(),
            editor: None,
            loading: true,
            files: Arc::default(),
            scripts: Some(Arc::default()),
            recent: false,
        };
        self.palette = None;
        self.open_palette(Some(list), window, cx);
        cx.spawn_in(window, async move |this, cx| {
            let at = root.clone();
            let choices = cx
                .background_executor()
                .spawn(async move { gather_scripts(&settings, &at, host.as_ref()) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                // For smoke runs: TEMPEST_RUN_SCRIPT=name runs that script
                // rather than offering the list.
                let wanted = std::env::var("TEMPEST_RUN_SCRIPT").ok();
                if let Some(choice) =
                    choices.iter().find(|choice| Some(&choice.name) == wanted.as_ref())
                {
                    this.palette = None;
                    return this.run_script(root.clone(), choice.clone(), window, cx);
                }
                if let Some(list) = this.palette.as_mut().and_then(|palette| palette.files.as_mut())
                    && list.root == root
                    && list.scripts.is_some()
                {
                    list.files = Arc::new(choices.iter().map(ScriptChoice::shown).collect());
                    list.scripts = Some(Arc::new(choices));
                    list.loading = false;
                    this.refresh_file_matches(window, cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Run a script in the worktree, asking for its parameters first if
    /// it has any.
    pub(super) fn run_script(
        &mut self,
        worktree: String,
        choice: ScriptChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if choice.parameters.is_empty() {
            self.start_script(worktree, choice, BTreeMap::new(), cx);
            return;
        }
        let values = choice
            .parameters
            .iter()
            .map(|parameter| {
                let name = parameter.name.clone();
                cx.new(|cx| InputState::new(window, cx).placeholder(name))
            })
            .collect();
        self.open_dialog(Dialog::ScriptParameters { worktree, choice, values }, window, cx);
    }

    pub(super) fn start_script(
        &mut self,
        worktree_path: String,
        choice: ScriptChoice,
        parameters: BTreeMap<String, String>,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        self.core.update(cx, |core, cx| core.start_script(worktree_path, choice, parameters, cx))
    }

    pub(super) fn stop_run_tab(&mut self, worktree: &str, tab_id: &str, cx: &mut Context<Self>) {
        self.core.update(cx, |core, cx| core.stop_run_tab(worktree, tab_id, cx));
    }

    /// The Run pane of a worktree, when it is showing.
    pub(super) fn render_run_pane(
        &self,
        worktree: &str,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.owns_run_pane(worktree, cx) {
            return None;
        }
        let (height, active_id, tab_snapshots) = {
            let core = self.core.read(cx);
            let pane = core.run_panes.get(worktree).filter(|pane| pane.visible)?;
            let tabs: Vec<(String, String, Entity<TerminalView>)> = pane
                .tabs
                .iter()
                .map(|tab| (tab.id.clone(), tab.label.clone(), tab.view.clone()))
                .collect();
            (pane.height.unwrap_or(HEIGHT), pane.active.clone(), tabs)
        };
        let active = tab_snapshots.iter().find(|(id, _, _)| Some(id) == active_id.as_ref());
        let path = worktree.to_owned();

        let tool = |id: &'static str, icon: IconName, tip: &'static str| {
            Button::new(id).ghost().xsmall().icon(icon).tooltip(tip)
        };
        let mut toolbar = div()
            .h(px(30.))
            .flex_none()
            .px_2()
            .flex()
            .items_center()
            .gap_1()
            .border_b_1()
            .border_color(theme::surface0())
            .child(
                div()
                    .mr_1()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .text_size(px(11.))
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(theme::subtext())
                    .child(Icon::new(IconName::Terminal).with_size(px(13.)))
                    .child("RUN"),
            )
            .child(
                Button::new("run-new")
                    .ghost()
                    .xsmall()
                    .icon(Icon::new(IconName::Play).text_color(theme::green()))
                    .label("Run Script…")
                    .on_click(
                        cx.listener(|this, _, window, cx| this.open_script_palette(window, cx)),
                    ),
            );
        if let Some((tab_id, _, tab_view)) = active {
            let (worktree, id) = (path.clone(), tab_id.clone());
            toolbar = toolbar.child(tool("run-restart", IconName::RotateCw, "Restart").on_click(
                cx.listener(move |this, _, _, cx| {
                    this.core.update(cx, |core, cx| core.restart_run_tab(&worktree, &id, cx));
                }),
            ));
            if tab_view.read(cx).exit_code().is_none() {
                let (worktree, id) = (path.clone(), tab_id.clone());
                toolbar = toolbar.child(tool("run-stop", IconName::Square, "Stop").on_click(
                    cx.listener(move |this, _, _, cx| this.stop_run_tab(&worktree, &id, cx)),
                ));
            }
        }
        let toolbar = toolbar.child(div().flex_1()).child(
            tool("run-hide", IconName::ChevronDown, "Hide Run Pane")
                .on_click(cx.listener(|this, _, _, cx| this.toggle_run_pane(cx))),
        );

        let mut tabs = div()
            .h(px(26.))
            .flex_none()
            .flex()
            .items_center()
            .overflow_hidden()
            .border_b_1()
            .border_color(theme::surface0());
        for (tab_id, tab_label, tab_view) in &tab_snapshots {
            let selected = Some(tab_id) == active_id.as_ref();
            let exit = tab_view.read(cx).exit_code();
            // Running, ended well, or ended badly.
            let dot = match exit {
                None => theme::green(),
                Some(Some(0)) => theme::overlay(),
                Some(_) => theme::red(),
            };
            let (select_in, select_id) = (path.clone(), tab_id.clone());
            let (close_in, close_id) = (path.clone(), tab_id.clone());
            tabs = tabs.child(
                div()
                    .id(SharedString::from(format!("run-tab-{tab_id}")))
                    .h_full()
                    .px_3()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(12.))
                    .cursor_pointer()
                    .text_color(if selected { theme::text() } else { theme::overlay() })
                    .when(selected, |tab| tab.bg(theme::surface0()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let target = this.core.update(cx, |core, cx| {
                            let target = core.run_panes.get_mut(&select_in).and_then(|pane| {
                                pane.active = Some(select_id.clone());
                                pane.tabs
                                    .iter()
                                    .find(|tab| tab.id == select_id)
                                    .map(|tab| (tab.view.clone(), tab.terminal_id.clone()))
                            });
                            cx.notify();
                            target
                        });
                        if let Some((view, terminal_id)) = target {
                            view.read(cx).focus_handle().focus(window, cx);
                            if window.is_window_active() {
                                this.core.update(cx, |core, cx| {
                                    core.mark_terminal_seen(&terminal_id, cx)
                                });
                            }
                            cx.notify();
                        }
                    }))
                    .child(div().size(px(6.)).rounded_full().bg(dot))
                    .child(tab_label.clone())
                    .child(
                        div()
                            .id(SharedString::from(format!("run-tab-close-{tab_id}")))
                            .text_color(theme::overlay())
                            .hover(|style| style.text_color(theme::text()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.core.update(cx, |core, cx| {
                                    core.close_run_tab(&close_in, &close_id, cx);
                                });
                            }))
                            .child("×"),
                    ),
            );
        }

        let body: AnyElement = match active {
            Some((_, _, view)) => view.clone().into_any_element(),
            None => div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.))
                .text_color(theme::overlay())
                .child("No scripts running.")
                .into_any_element(),
        };
        Some(
            div()
                .h(px(height))
                .w_full()
                .flex_none()
                .flex()
                .flex_col()
                .bg(theme::base())
                // The top edge, to drag.
                .child(
                    div()
                        .id("run-pane-edge")
                        .debug_selector(|| "run-pane-edge".to_owned())
                        .h(px(4.))
                        .w_full()
                        .flex_none()
                        .cursor_row_resize()
                        .border_t_1()
                        .border_color(theme::surface0())
                        .hover(|style| style.bg(theme::surface1()))
                        .on_mouse_down(
                            gpui_kit::MouseButton::Left,
                            cx.listener(|this, event: &gpui_kit::MouseDownEvent, _, cx| {
                                this.run_pane_drag = Some(event.position.y);
                                cx.stop_propagation();
                            }),
                        ),
                )
                .child(toolbar)
                .child(tabs)
                .child(div().flex_1().min_h_0().px_2().pt_1().overflow_hidden().child(body))
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{app_on_repo, eventually};
    use super::*;
    use gpui_kit::{TestAppContext, VisualTestContext};

    #[test]
    fn justfile_recipes_are_offered_unless_hidden_or_turned_off() {
        use tempest_core::config::RepoSettings;
        let mut files = BuildFiles::default();
        files
            .texts
            .insert("justfile".to_owned(), "build:\n    cargo build\nlint:\n    true\n".to_owned());
        let offered = |settings: &RepoSettings| -> Vec<(&'static str, String, Option<String>)> {
            gather_scripts_from(settings, &files)
                .into_iter()
                .map(|choice| (choice.source, choice.name, choice.script))
                .collect()
        };
        assert_eq!(
            offered(&RepoSettings::default()),
            [
                ("Justfile", "build".to_owned(), Some("just build".to_owned())),
                ("Justfile", "lint".to_owned(), Some("just lint".to_owned())),
            ]
        );
        let hidden = RepoSettings {
            hidden_just_scripts: Some(vec!["build".to_owned()]),
            ..Default::default()
        };
        assert_eq!(offered(&hidden).len(), 1);
        let off = RepoSettings { disable_just_scripts: Some(true), ..Default::default() };
        assert!(offered(&off).is_empty());
    }

    fn output(view: &Entity<AppView>, worktree: &str, cx: &mut VisualTestContext) -> String {
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let pane = &core.run_panes[worktree];
            let tab = pane.tabs.iter().find(|tab| Some(&tab.id) == pane.active.as_ref()).unwrap();
            let snapshot = tab.view.read(cx).terminal().snapshot();
            snapshot.runs.iter().map(|run| run.text.as_str()).collect::<Vec<_>>().join(" ")
        })
    }

    #[gpui_kit::test]
    fn a_script_file_named_like_an_option_is_run_as_a_file(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = scratch.worktree.clone();
        // The file Edit would have made for this path: in the worktree.
        let file =
            tempest_core::scripts::script_file("-n", &worktree, &tempest_core::config::home_dir());
        assert_eq!(file, std::path::Path::new(&worktree).join("-n"));
        std::fs::write(&file, "echo \"ran the $0 file\"\n").unwrap();
        let choice = ScriptChoice {
            source: "Custom",
            name: "dash".to_owned(),
            script: None,
            script_path: Some("-n".to_owned()),
            parameters: Vec::new(),
            output_behavior: ScriptOutputBehavior::KeepOpen,
        };
        view.update_in(cx, |app, window, cx| app.run_script(worktree.clone(), choice, window, cx));
        // zsh given `-n` alone would read it as "do not run commands".
        eventually(cx, "the file is run", |cx| {
            view.read_with(cx, |app, cx| app.core.read(cx).run_pane_visible(&worktree))
                && output(&view, &worktree, cx).contains("ran the /")
        });
    }

    #[gpui_kit::test]
    fn scripts_of_a_folder_on_a_host_are_found_and_run_there(cx: &mut TestAppContext) {
        use crate::host_fs::test_support::ScratchHost;
        use tempest_core::config::{CustomScript, RepoSettings};
        use tempest_term::hosted::SessionHost;

        let Some(host) = ScratchHost::start_with_isolated_home("run") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        // A folder standing in for one on the host, with a package.json
        // that yarn runs, and a repository there linked to the one here.
        let far = tempfile::tempdir().unwrap();
        let far_dir = far.path().canonicalize().unwrap();
        let there = far_dir.to_string_lossy().into_owned();
        std::fs::write(far_dir.join("package.json"), r#"{ "scripts": { "dev": "vite" } }"#)
            .unwrap();
        std::fs::write(far_dir.join("yarn.lock"), "").unwrap();

        let (_scratch, view, cx) = app_on_repo(cx);
        let machines = host.client.machines().unwrap();
        let worktree = view.update_in(cx, |app, window, cx| {
            let worktree = app.core.update(cx, |core, _| {
                core.host = Some(SessionHost::from_client(host.client.clone()));
                core.machines = machines;
                let local = core.repos[0].path.clone();
                let worktree = core.host_folders.add(&host.machine, &there).unwrap();
                core.host_folders.add_repo(tempest_core::hosts::HostRepo {
                    machine: host.machine.clone(),
                    path: there.clone(),
                    name: "far".to_owned(),
                    local_repo: Some(local.clone()),
                    origin: None,
                    managed: false,
                });
                core.host_folders.folders.last_mut().unwrap().repo = Some(there.clone());
                core.repo_settings.insert(
                    local,
                    RepoSettings {
                        custom_scripts: Some(vec![CustomScript {
                            id: "1".to_owned(),
                            name: "where".to_owned(),
                            script: "printf '%s|%s|%s' \"$WORKTREE_NAME\" \"$PWD\" \"$WHO\" > ran.txt; echo ran-there; sleep 300".to_owned(),
                            script_path: None,
                            parameters: None,
                            show_output: None,
                            run_mode: None,
                            output_behavior: None,
                        }]),
                        ..Default::default()
                    },
                );
                worktree
            });
            app.select_worktree(&worktree, window, cx);
            worktree
        });

        // Found by reading the folder there: the repository's own first.
        eventually(cx, "the host folder's scripts are found", |cx| {
            view.read_with(cx, |app, cx| app.core.read(cx).scripts.contains_key(&worktree))
        });
        let choices = view.read_with(cx, |app, cx| app.core.read(cx).scripts[&worktree].clone());
        let found: Vec<(&str, &str, Option<&str>)> = choices
            .iter()
            .map(|choice| (choice.source, choice.name.as_str(), choice.script.as_deref()))
            .collect();
        assert_eq!(found[1], ("package.json", "dev", Some("yarn run dev")));
        assert_eq!(found.len(), 2);
        let mut custom = choices[0].clone();
        assert_eq!(custom.name, "where");

        // Run there, in that folder, told about it, through herdr-core.
        custom.parameters.clear();
        let params = BTreeMap::from([("WHO".to_owned(), "tester".to_owned())]);
        let tab = view
            .update_in(cx, |app, _, cx| app.start_script(worktree.clone(), custom, params, cx))
            .unwrap();
        eventually(cx, "the script runs on the host", |cx| {
            far_dir.join("ran.txt").exists() && output(&view, &worktree, cx).contains("ran-there")
        });
        let name = view.read_with(cx, |app, cx| {
            app.core.read(cx).host_folders.find(&worktree).unwrap().name.clone()
        });
        assert_eq!(
            std::fs::read_to_string(far_dir.join("ran.txt")).unwrap(),
            format!("{name}|{there}|tester")
        );
        let ours = |kind: &str| {
            host.client
                .list_all(&BTreeMap::new())
                .unwrap()
                .into_iter()
                .filter(|terminal| {
                    terminal.is_live()
                        && terminal.labels.get(tempest_hc::labels::KIND).map(String::as_str)
                            == Some(kind)
                })
                .count()
        };
        assert_eq!(ours(RUN_KIND), 1, "a terminal on the host");
        // It is the Run pane's, not a tab of the folder's panes.
        cx.run_until_parked();
        let run_terminal = view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let terminal = core.run_panes[&worktree].tabs[0].terminal_id.clone();
            let in_panes = core.trees.get(&worktree).is_some_and(|tree| {
                tree.all_panes().iter().any(|pane| {
                    pane.tabs.iter().any(|tab| tab.terminal_id.as_deref() == Some(&terminal))
                })
            });
            assert!(!in_panes, "the script's terminal is not adopted as a tab");
            terminal
        });

        // Stop ends it there and leaves what it printed.
        view.update_in(cx, |app, _, cx| app.stop_run_tab(&worktree, &tab, cx));
        eventually(cx, "the script has ended", |cx| {
            ours(RUN_KIND) == 0
                && view.read_with(cx, |app, cx| {
                    app.core.read(cx).run_panes[&worktree].tabs[0]
                        .view
                        .read(cx)
                        .exit_code()
                        .is_some()
                })
        });
        assert!(output(&view, &worktree, cx).contains("ran-there"));

        // Restart runs it there again, in the same tab; closing the tab ends it.
        std::fs::remove_file(far_dir.join("ran.txt")).unwrap();
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, cx| core.restart_run_tab(&worktree, &tab, cx));
        });
        eventually(cx, "the script runs again", |_| {
            far_dir.join("ran.txt").exists() && ours(RUN_KIND) == 1
        });
        view.read_with(cx, |app, cx| {
            let tabs = &app.core.read(cx).run_panes[&worktree].tabs;
            assert_eq!(tabs.len(), 1);
            assert_ne!(tabs[0].terminal_id, run_terminal, "a new run");
        });
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, cx| core.close_run_tab(&worktree, &tab, cx));
        });
        eventually(cx, "closing the tab ends it there", |_| ours(RUN_KIND) == 0);

        // A script left on the host (as by an app that could not reach it
        // as it quit) is never made a tab when its terminal is heard of.
        let left = view
            .update_in(cx, |app, _, cx| {
                let choice = ScriptChoice {
                    source: "Custom",
                    name: "left".to_owned(),
                    script: Some("sleep 300".to_owned()),
                    script_path: None,
                    parameters: Vec::new(),
                    output_behavior: ScriptOutputBehavior::KeepOpen,
                };
                app.start_script(worktree.clone(), choice, BTreeMap::new(), cx)
            })
            .unwrap();
        eventually(cx, "the second script runs", |_| ours(RUN_KIND) == 1);
        let record = host
            .client
            .list_all(&BTreeMap::new())
            .unwrap()
            .into_iter()
            .find(|terminal| {
                terminal.is_live()
                    && terminal.labels.get(tempest_hc::labels::KIND).map(String::as_str)
                        == Some(RUN_KIND)
            })
            .unwrap();
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, cx| {
                let pane = core.run_panes.get_mut(&worktree).unwrap();
                let tab = pane.tabs.iter().position(|tab| tab.id == left).unwrap();
                let id = pane.tabs.remove(tab).terminal_id;
                core.adopt_created(&id, record, cx);
                assert!(
                    core.trees.get(&worktree).is_none_or(|tree| tree.all_panes().iter().all(
                        |pane| pane.tabs.iter().all(|t| t.terminal_id.as_deref() != Some(&id))
                    )),
                    "not adopted"
                );
            });
        });
        eventually(cx, "it is ended", |_| ours(RUN_KIND) == 0);

        // A script that ends before its output is attached still shows it.
        let quick = ScriptChoice {
            source: "Custom",
            name: "quick".to_owned(),
            script: Some("echo quick-output".to_owned()),
            script_path: None,
            parameters: Vec::new(),
            output_behavior: ScriptOutputBehavior::KeepOpen,
        };
        let quick = view
            .update_in(cx, |app, _, cx| {
                app.start_script(worktree.clone(), quick, BTreeMap::new(), cx)
            })
            .unwrap();
        eventually(cx, "a quick script's output is shown", |cx| {
            let ended = view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                let tab =
                    core.run_panes[&worktree].tabs.iter().find(|tab| tab.id == quick).unwrap();
                tab.view.read(cx).exit_code().is_some()
            });
            ended && output(&view, &worktree, cx).contains("quick-output")
        });

        // Stopped while its machine is out of reach, a script never starts
        // there, even when the machine comes back.
        host.reachable(false);
        host.cut();
        eventually(cx, "the machine is out of reach", |_| {
            host.client
                .machines()
                .unwrap()
                .iter()
                .any(|m| m.name == host.machine && !m.is_connected())
        });
        let never = ScriptChoice {
            source: "Custom",
            name: "never".to_owned(),
            script: Some("touch never.txt; sleep 300".to_owned()),
            script_path: None,
            parameters: Vec::new(),
            output_behavior: ScriptOutputBehavior::KeepOpen,
        };
        let never = view
            .update_in(cx, |app, _, cx| {
                app.start_script(worktree.clone(), never, BTreeMap::new(), cx)
            })
            .unwrap();
        eventually(cx, "its tab is there", |cx| {
            view.read_with(cx, |app, cx| app.core.read(cx).run_tab(&worktree, &never).is_some())
        });
        view.update_in(cx, |app, _, cx| app.stop_run_tab(&worktree, &never, cx));
        cx.run_until_parked();
        host.reachable(true);
        eventually(cx, "the machine is back", |_| {
            host.client
                .machines()
                .unwrap()
                .iter()
                .any(|m| m.name == host.machine && m.is_connected())
        });
        std::thread::sleep(std::time::Duration::from_secs(3));
        cx.run_until_parked();
        assert!(!far_dir.join("never.txt").exists(), "a stopped launch never starts");
        assert_eq!(ours(RUN_KIND), 0);
    }

    #[gpui_kit::test]
    fn a_script_runs_in_the_run_pane_and_can_be_run_again(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = scratch.worktree.clone();
        // A script with a parameter asks for it first.
        let choice = ScriptChoice {
            source: "Custom",
            name: "greet".to_owned(),
            script: Some("echo \"hello $WHO from $WORKTREE_NAME\"; sleep 30".to_owned()),
            script_path: None,
            parameters: vec![tempest_core::config::ScriptParameter {
                name: "WHO".to_owned(),
                display_name: "Who".to_owned(),
            }],
            output_behavior: ScriptOutputBehavior::KeepOpen,
        };
        view.update_in(cx, |app, window, cx| app.run_script(worktree.clone(), choice, window, cx));
        cx.run_until_parked();
        cx.simulate_input("tester");
        cx.simulate_keystrokes("enter");
        eventually(cx, "the script prints", |cx| {
            view.read_with(cx, |app, cx| app.core.read(cx).run_pane_visible(&worktree))
                && output(&view, &worktree, cx).contains("hello tester from default")
        });
        let tab = view.read_with(cx, |app, cx| {
            let tab = &app.core.read(cx).run_panes[&worktree].tabs[0];
            assert_eq!(tab.label, "greet");
            assert_eq!(tab.view.read(cx).exit_code(), None);
            tab.id.clone()
        });

        // Stop ends it and leaves what it printed.
        view.update_in(cx, |app, _, cx| app.stop_run_tab(&worktree, &tab, cx));
        eventually(cx, "the script has ended", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).run_panes[&worktree].tabs[0].view.read(cx).exit_code().is_some()
            })
        });
        assert!(output(&view, &worktree, cx).contains("hello tester"));

        // Restart runs it again, in the same tab, with the same parameter.
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, cx| core.restart_run_tab(&worktree, &tab, cx));
        });
        eventually(cx, "the script prints again", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).run_panes[&worktree].tabs[0].view.read(cx).exit_code().is_none()
            }) && output(&view, &worktree, cx).contains("hello tester from default")
        });
        view.read_with(cx, |app, cx| {
            assert_eq!(app.core.read(cx).run_panes[&worktree].tabs.len(), 1)
        });

        // Closing the tab leaves the pane open and empty.
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, cx| core.close_run_tab(&worktree, &tab, cx));
        });
        view.read_with(cx, |app, cx| {
            let pane = &app.core.read(cx).run_panes[&worktree];
            assert!(pane.tabs.is_empty() && pane.active.is_none() && pane.visible);
        });
    }

    #[gpui_kit::test]
    fn run_pane_forwards_osc_notifications_and_withdraws_when_seen(cx: &mut TestAppContext) {
        use tempest_core::attention::{Effect, notification_terminal};

        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = scratch.worktree.clone();
        // Keep the window inactive while the script emits OSC 9 and OSC 99 so
        // the banners are not withdrawn immediately on arrival.
        let choice = ScriptChoice {
            source: "Custom",
            name: "notify".to_owned(),
            script: Some(
                "printf '\\033]9;Build complete\\007\\033]99;i=1:d=1:p=body;All 42 checks passed\\033\\\\ready\\n'; sleep 30"
                    .to_owned(),
            ),
            script_path: None,
            parameters: Vec::new(),
            output_behavior: ScriptOutputBehavior::KeepOpen,
        };
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| core.performed_effects.clear());
            app.run_script(worktree.clone(), choice, window, cx);
        });

        eventually(cx, "both OSC 9 and OSC 99 notifications arrive from the Run pane", |cx| {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .performed_effects
                    .iter()
                    .filter(|effect| matches!(effect, Effect::Notify(_)))
                    .count()
                    >= 2
            })
        });

        let (terminal_id, banners) = view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let tab = &core.run_panes[&worktree].tabs[0];
            let posted: Vec<_> = core
                .performed_effects
                .iter()
                .filter_map(|effect| match effect {
                    Effect::Notify(n) => Some(n.clone()),
                    _ => None,
                })
                .collect();
            (tab.terminal_id.clone(), posted)
        });
        assert_eq!(banners.len(), 2);
        assert_eq!((banners[0].title.as_str(), banners[0].body.as_str()), ("Build complete", ""));
        assert_eq!(
            (banners[1].title.as_str(), banners[1].body.as_str()),
            ("Terminal", "All 42 checks passed")
        );
        for banner in &banners {
            assert_eq!(banner.worktree_path, worktree);
            assert_eq!(banner.terminal_id.as_deref(), Some(terminal_id.as_str()));
            assert_eq!(notification_terminal(&banner.identifier), Some(terminal_id.as_str()));
        }

        // Agent status syncs must not evict live Run pane OSC banners.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.performed_effects.clear();
                core.sync_attention(cx);
            });
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let effects = &app.core.read(cx).performed_effects;
            assert!(
                !effects.iter().any(|e| matches!(e, Effect::Withdraw(_))),
                "sync_attention must keep Run pane banners alive: {:?}",
                effects
            );
        });

        // Hide the Run pane before activating the window: hidden Run tab banners stay up.
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| core.performed_effects.clear());
            app.toggle_run_pane(cx);
            window.activate_window();
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(!core.run_pane_visible(&worktree));
            assert!(
                !core.performed_effects.iter().any(|e| matches!(e, Effect::Withdraw(_))),
                "hidden Run pane banners must stay until shown: {:?}",
                core.performed_effects
            );
        });

        // Showing the Run pane again withdraws both OSC banners.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| core.performed_effects.clear());
            app.toggle_run_pane(cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let effects = &app.core.read(cx).performed_effects;
            for banner in &banners {
                assert!(
                    effects.contains(&Effect::Withdraw(banner.identifier.clone())),
                    "expected {} to be withdrawn when Run pane became visible, got {:?}",
                    banner.identifier,
                    effects
                );
            }
        });
    }

    #[gpui_kit::test]
    fn run_pane_osc_respects_policy_and_withdraws_on_click_restart_close_and_forget(
        cx: &mut TestAppContext,
    ) {
        use tempest_core::attention::Effect;
        use tempest_core::config::NotificationsConfig;

        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = scratch.worktree.clone();
        let make_script = |name: &str| ScriptChoice {
            source: "Custom",
            name: name.to_owned(),
            script: Some("sleep 30".to_owned()),
            script_path: None,
            parameters: Vec::new(),
            output_behavior: ScriptOutputBehavior::KeepOpen,
        };

        view.update_in(cx, |app, window, cx| {
            window.activate_window();
            app.run_script(worktree.clone(), make_script("alpha"), window, cx);
        });
        eventually(cx, "first run tab is open", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).run_panes.get(&worktree).is_some_and(|pane| pane.tabs.len() == 1)
            })
        });

        view.update_in(cx, |app, window, cx| {
            app.run_script(worktree.clone(), make_script("beta"), window, cx);
        });
        eventually(cx, "second run tab is open", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).run_panes.get(&worktree).is_some_and(|pane| pane.tabs.len() == 2)
            })
        });

        let (alpha_id, alpha_term, beta_id, beta_term) = view.read_with(cx, |app, cx| {
            let tabs = &app.core.read(cx).run_panes[&worktree].tabs;
            (
                tabs[0].id.clone(),
                tabs[0].terminal_id.clone(),
                tabs[1].id.clone(),
                tabs[1].terminal_id.clone(),
            )
        });

        // Global silence suppresses Run pane OSC notifications.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.config.notifications =
                    Some(NotificationsConfig { silenced: Some(true), ..Default::default() });
                core.performed_effects.clear();
                core.terminal_notification(&alpha_term, "Silenced", None, cx);
            });
        });
        view.read_with(cx, |app, cx| assert!(app.core.read(cx).performed_effects.is_empty()));

        // Worktree mute suppresses Run pane OSC notifications for that worktree.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.config.notifications = Some(NotificationsConfig {
                    muted_worktree_paths: Some(vec![worktree.clone()]),
                    ..Default::default()
                });
                core.performed_effects.clear();
                core.terminal_notification(&alpha_term, "Muted worktree", None, cx);
            });
        });
        view.read_with(cx, |app, cx| assert!(app.core.read(cx).performed_effects.is_empty()));

        // Re-enable notifications; avoid touching real `gh` when PR Review opens.
        // With the Run pane logically visible under PR Review, PR Review alone
        // must keep an active Run tab's banner from being withdrawn until clicked.
        let beta_under_review = view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.config.notifications = None;
                core.config.gh_path = Some("/usr/bin/false".into());
            });
            app.set_pr_review_open(true, window, cx);
            app.core.update(cx, |core, cx| {
                core.performed_effects.clear();
                core.terminal_notification(&beta_term, "Beta under review", Some("done"), cx);
                core.performed_effects
                    .iter()
                    .find_map(|effect| match effect {
                        Effect::Notify(n) => Some(n.identifier.clone()),
                        _ => None,
                    })
                    .expect("posted beta under review banner")
            })
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(core.run_pane_visible(&worktree));
            assert!(
                !core.performed_effects.contains(&Effect::Withdraw(beta_under_review.clone())),
                "PR Review must keep covered Run pane banner alive: {:?}",
                core.performed_effects
            );
        });
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| core.performed_effects.clear());
            app.focus_terminal(beta_term.clone(), cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(!app.pr_review_open, "clicking Run banner must leave PR Review");
            assert!(core.run_pane_visible(&worktree));
            assert_eq!(core.run_panes[&worktree].active.as_deref(), Some(beta_id.as_str()));
            assert!(
                core.performed_effects.contains(&Effect::Withdraw(beta_under_review.clone())),
                "expected {beta_under_review} to be withdrawn on click, got {:?}",
                core.performed_effects
            );
        });

        // Clicking a hidden background Run tab's banner reveals the Run pane on that
        // tab and withdraws its banner.
        let alpha_banner = view.update(cx, |app, cx| {
            app.toggle_run_pane(cx);
            app.core.update(cx, |core, cx| {
                core.performed_effects.clear();
                core.terminal_notification(&alpha_term, "Alpha ready", Some("done"), cx);
                core.performed_effects
                    .iter()
                    .find_map(|effect| match effect {
                        Effect::Notify(n) => Some(n.identifier.clone()),
                        _ => None,
                    })
                    .expect("posted alpha banner")
            })
        });
        cx.run_until_parked();

        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| core.performed_effects.clear());
            app.focus_terminal(alpha_term.clone(), cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(core.run_pane_visible(&worktree), "clicking Run banner must show Run pane");
            assert_eq!(core.run_panes[&worktree].active.as_deref(), Some(alpha_id.as_str()));
            assert!(
                core.performed_effects.contains(&Effect::Withdraw(alpha_banner.clone())),
                "expected {alpha_banner} to be withdrawn on click, got {:?}",
                core.performed_effects
            );
        });

        // Restarting a background Run tab withdraws the old run's banner and rotates its terminal id.
        let beta_banner_1 = view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.performed_effects.clear();
                core.terminal_notification(&beta_term, "Beta v1", None, cx);
                core.performed_effects
                    .iter()
                    .find_map(|effect| match effect {
                        Effect::Notify(n) => Some(n.identifier.clone()),
                        _ => None,
                    })
                    .expect("posted beta banner")
            })
        });
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.performed_effects.clear();
                core.restart_run_tab(&worktree, &beta_id, cx);
            });
        });
        let beta_term_2 = view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(
                core.performed_effects.contains(&Effect::Withdraw(beta_banner_1.clone())),
                "restarting must withdraw old run's banner, got {:?}",
                core.performed_effects
            );
            let new_term = core.run_tab(&worktree, &beta_id).unwrap().terminal_id.clone();
            assert_ne!(new_term, beta_term);
            new_term
        });

        // Closing a Run tab withdraws its OSC banner.
        let beta_banner_2 = view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.performed_effects.clear();
                core.terminal_notification(&beta_term_2, "Beta v2", None, cx);
                core.performed_effects
                    .iter()
                    .find_map(|effect| match effect {
                        Effect::Notify(n) => Some(n.identifier.clone()),
                        _ => None,
                    })
                    .expect("posted beta v2 banner")
            })
        });
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.performed_effects.clear();
                core.close_run_tab(&worktree, &beta_id, cx);
            });
        });
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(
                core.performed_effects.contains(&Effect::Withdraw(beta_banner_2.clone())),
                "closing Run tab must withdraw its banner, got {:?}",
                core.performed_effects
            );
        });

        // Forgetting a worktree's Run pane withdraws its remaining tabs' banners.
        let alpha_banner_2 = view.update(cx, |app, cx| {
            app.toggle_run_pane(cx);
            app.core.update(cx, |core, cx| {
                core.performed_effects.clear();
                core.terminal_notification(&alpha_term, "Alpha final", None, cx);
                core.performed_effects
                    .iter()
                    .find_map(|effect| match effect {
                        Effect::Notify(n) => Some(n.identifier.clone()),
                        _ => None,
                    })
                    .expect("posted second alpha banner")
            })
        });
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.performed_effects.clear();
                core.forget_run_pane(&worktree, cx);
            });
        });
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(
                core.performed_effects.contains(&Effect::Withdraw(alpha_banner_2.clone())),
                "forgetting Run pane must withdraw remaining banners, got {:?}",
                core.performed_effects
            );
        });
    }

    #[gpui_kit::test]
    fn blocking_overlay_keeps_run_banner_and_defers_click_reveal_until_closed(
        cx: &mut TestAppContext,
    ) {
        use tempest_core::attention::Effect;

        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = scratch.worktree.clone();
        let choice = ScriptChoice {
            source: "Custom",
            name: "covered".to_owned(),
            script: Some("sleep 30".to_owned()),
            script_path: None,
            parameters: Vec::new(),
            output_behavior: ScriptOutputBehavior::KeepOpen,
        };
        view.update_in(cx, |app, window, cx| {
            app.run_script(worktree.clone(), choice, window, cx);
        });
        eventually(cx, "run tab is open", |cx| {
            view.read_with(cx, |app, cx| app.core.read(cx).run_terminal_ids().next().is_some())
        });
        let run_term = view.read_with(cx, |app, cx| {
            app.core.read(cx).run_terminal_ids().next().unwrap().to_owned()
        });

        // Open Settings over the visible Run pane, then activate the window and post
        // an OSC banner: the overlay covers the Run pane, so activation must not mark
        // the tab seen or withdraw its banner.
        let banner = view.update_in(cx, |app, window, cx| {
            app.settings_open = true;
            window.activate_window();
            app.core.update(cx, |core, cx| {
                core.performed_effects.clear();
                core.terminal_notification(&run_term, "Covered notice", None, cx);
                core.performed_effects
                    .iter()
                    .find_map(|effect| match effect {
                        Effect::Notify(n) => Some(n.identifier.clone()),
                        _ => None,
                    })
                    .expect("posted banner")
            })
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let effects = &app.core.read(cx).performed_effects;
            assert!(
                !effects.contains(&Effect::Withdraw(banner.clone())),
                "banner must not withdraw while Settings covers the Run pane: {:?}",
                effects
            );
        });

        // Clicking the banner while Settings is open defers reveal and keeps the banner.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| core.performed_effects.clear());
            app.focus_terminal(run_term.clone(), cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let effects = &app.core.read(cx).performed_effects;
            assert_eq!(app.focus_request.as_deref(), Some(run_term.as_str()));
            assert!(
                !effects.contains(&Effect::Withdraw(banner.clone())),
                "click-through must wait for blocking overlay to close: {:?}",
                effects
            );
        });

        // Closing Settings completes the deferred reveal and withdraws the banner.
        view.update(cx, |app, cx| {
            app.settings_open = false;
            cx.notify();
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let effects = &app.core.read(cx).performed_effects;
            assert!(app.focus_request.is_none());
            assert!(
                effects.contains(&Effect::Withdraw(banner.clone())),
                "expected {banner} to withdraw once Settings closed, got {:?}",
                effects
            );
        });
    }

    #[gpui_kit::test]
    fn renamed_or_removed_worktree_forgets_run_pane_and_invalidates_pending_launch(
        cx: &mut TestAppContext,
    ) {
        use tempest_core::attention::Effect;

        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = scratch.worktree.clone();
        let repo_id = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].id.clone());
        let choice = |name: &str| ScriptChoice {
            source: "Custom",
            name: name.to_owned(),
            script: Some("sleep 30".to_owned()),
            script_path: None,
            parameters: Vec::new(),
            output_behavior: ScriptOutputBehavior::KeepOpen,
        };

        // 1. External worktree removal via sidebar refresh forgets its Run pane and banner.
        view.update_in(cx, |app, window, cx| {
            app.run_script(worktree.clone(), choice("external-gone"), window, cx);
        });
        eventually(cx, "run tab opened", |cx| {
            view.read_with(cx, |app, cx| app.core.read(cx).run_terminal_ids().next().is_some())
        });
        let term = view.read_with(cx, |app, cx| {
            app.core.read(cx).run_terminal_ids().next().unwrap().to_owned()
        });
        let banner = view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.performed_effects.clear();
                core.terminal_notification(&term, "Gone worktree", None, cx);
                core.performed_effects
                    .iter()
                    .find_map(|effect| match effect {
                        Effect::Notify(n) => Some(n.identifier.clone()),
                        _ => None,
                    })
                    .expect("posted banner")
            })
        });
        let saved_worktrees =
            view.read_with(cx, |app, cx| app.core.read(cx).worktrees[&repo_id].clone());
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.performed_effects.clear();
                core.apply_worktree_changes(vec![(repo_id.clone(), Vec::new())], cx);
            });
        });
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(!core.run_panes.contains_key(&worktree));
            assert!(core.performed_effects.contains(&Effect::Withdraw(banner.clone())));
        });

        // 2. Renaming a worktree (`worktree_moved`) ends its Run pane and withdraws its banners.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.worktrees.insert(repo_id.clone(), saved_worktrees.clone());
            });
        });
        view.update_in(cx, |app, window, cx| {
            app.run_script(worktree.clone(), choice("before-rename"), window, cx);
        });
        eventually(cx, "run tab before rename", |cx| {
            view.read_with(cx, |app, cx| app.core.read(cx).run_terminal_ids().next().is_some())
        });
        let rename_term = view.read_with(cx, |app, cx| {
            app.core.read(cx).run_terminal_ids().next().unwrap().to_owned()
        });
        let rename_banner = view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.performed_effects.clear();
                core.terminal_notification(&rename_term, "Renamed worktree", None, cx);
                core.performed_effects
                    .iter()
                    .find_map(|effect| match effect {
                        Effect::Notify(n) => Some(n.identifier.clone()),
                        _ => None,
                    })
                    .expect("posted rename banner")
            })
        });
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.performed_effects.clear();
                core.worktree_moved(&worktree, &format!("{worktree}-renamed"), cx);
            });
        });
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(!core.run_panes.contains_key(&worktree));
            assert!(core.performed_effects.contains(&Effect::Withdraw(rename_banner.clone())));
        });

        // 3. Forgetting a worktree while a launch is still pending must prevent its
        // continuation from recreating a Run pane even if the path is re-registered.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.worktrees.insert(repo_id.clone(), saved_worktrees);
                core.start_script(worktree.clone(), choice("in-flight"), BTreeMap::new(), cx);
                core.forget_run_pane(&worktree, cx);
            });
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            assert!(
                !app.core.read(cx).run_panes.contains_key(&worktree),
                "stale in-flight launch must not recreate a forgotten Run pane"
            );
        });
    }

    #[gpui_kit::test]
    fn run_pane_login_shell_sources_zprofile(cx: &mut TestAppContext) {
        if !tempest_core::shell::is_zsh(tempest_core::shell::login_shell()) {
            eprintln!("skipped: the login shell is not zsh, which ZDOTDIR is for");
            return;
        }
        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = scratch.worktree.clone();
        let zdotdir = scratch.config.join("zdotdir");
        std::fs::create_dir_all(&zdotdir).unwrap();
        std::fs::write(zdotdir.join(".zprofile"), "export TEMPEST_ZPROFILE_MARKER=from-zprofile\n")
            .unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| core.test_zdotdir = Some(zdotdir));
        });

        let choice = ScriptChoice {
            source: "Custom",
            name: "login-check".to_owned(),
            script: Some("echo \"marker=$TEMPEST_ZPROFILE_MARKER\"".to_owned()),
            script_path: None,
            parameters: Vec::new(),
            output_behavior: ScriptOutputBehavior::KeepOpen,
        };
        view.update_in(cx, |app, window, cx| app.run_script(worktree.clone(), choice, window, cx));
        eventually(cx, "real zsh -l login shell sourced .zprofile", |cx| {
            view.read_with(cx, |app, cx| app.core.read(cx).run_pane_visible(&worktree))
                && output(&view, &worktree, cx).contains("marker=from-zprofile")
        });
    }

    #[gpui_kit::test]
    fn close_on_complete_closes_tab_and_hides_pane_on_success_but_keeps_open_on_failure(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = scratch.worktree.clone();
        let marker = std::path::Path::new(&worktree).join("close-on-complete-ok.txt");

        // 1. Succeeding CloseOnComplete script closes its tab and hides the Run pane.
        let ok_choice = ScriptChoice {
            source: "Custom",
            name: "Format".to_owned(),
            script: Some(format!("echo ok > '{}'", marker.display())),
            script_path: None,
            parameters: Vec::new(),
            output_behavior: ScriptOutputBehavior::CloseOnComplete,
        };
        view.update_in(cx, |app, window, cx| {
            app.run_script(worktree.clone(), ok_choice, window, cx);
        });
        eventually(cx, "close-on-complete script ran, closed its tab, and hid the pane", |cx| {
            marker.exists()
                && view.read_with(cx, |app, cx| {
                    let core = app.core.read(cx);
                    !core.run_pane_visible(&worktree)
                        && core.run_panes.get(&worktree).is_some_and(|pane| pane.tabs.is_empty())
                })
        });

        // 2. Failing CloseOnComplete script keeps its tab and pane open for inspection.
        let fail_choice = ScriptChoice {
            source: "Custom",
            name: "Lint".to_owned(),
            script: Some("echo lint-boom; exit 3".to_owned()),
            script_path: None,
            parameters: Vec::new(),
            output_behavior: ScriptOutputBehavior::CloseOnComplete,
        };
        view.update_in(cx, |app, window, cx| {
            app.run_script(worktree.clone(), fail_choice, window, cx);
        });
        eventually(cx, "failing close-on-complete script stays open", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                core.run_pane_visible(&worktree)
                    && core.run_panes.get(&worktree).is_some_and(|pane| {
                        pane.tabs.len() == 1
                            && pane.tabs[0].view.read(cx).exit_code() == Some(Some(3))
                    })
            }) && output(&view, &worktree, cx).contains("lint-boom")
        });

        // Clean up the failed tab and start a visible KeepOpen server tab.
        let failed_id =
            view.read_with(cx, |app, cx| app.core.read(cx).run_panes[&worktree].tabs[0].id.clone());
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| core.close_run_tab(&worktree, &failed_id, cx));
        });
        let server_choice = ScriptChoice {
            source: "Custom",
            name: "Dev Server".to_owned(),
            script: Some("sleep 30".to_owned()),
            script_path: None,
            parameters: Vec::new(),
            output_behavior: ScriptOutputBehavior::KeepOpen,
        };
        view.update_in(cx, |app, window, cx| {
            app.run_script(worktree.clone(), server_choice, window, cx);
        });
        eventually(cx, "dev server tab is running in visible Run pane", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                core.run_pane_visible(&worktree)
                    && core.run_panes.get(&worktree).is_some_and(|pane| pane.tabs.len() == 1)
            })
        });
        let server_id =
            view.read_with(cx, |app, cx| app.core.read(cx).run_panes[&worktree].tabs[0].id.clone());

        // 3. When Run pane was already visible with another tab, CloseOnComplete closes
        //    only its own tab and leaves the pane visible on the remaining tab.
        let quick_marker = std::path::Path::new(&worktree).join("close-on-complete-2.txt");
        let quick_choice = ScriptChoice {
            source: "Custom",
            name: "Check".to_owned(),
            script: Some(format!("echo ok > '{}'", quick_marker.display())),
            script_path: None,
            parameters: Vec::new(),
            output_behavior: ScriptOutputBehavior::CloseOnComplete,
        };
        view.update_in(cx, |app, window, cx| {
            app.run_script(worktree.clone(), quick_choice, window, cx);
        });
        eventually(
            cx,
            "second close-on-complete closes itself while keeping server tab visible",
            |cx| {
                quick_marker.exists()
                    && view.read_with(cx, |app, cx| {
                        let core = app.core.read(cx);
                        core.run_pane_visible(&worktree)
                            && core.run_panes.get(&worktree).is_some_and(|pane| {
                                pane.tabs.len() == 1
                                    && pane.tabs[0].id == server_id
                                    && pane.active.as_deref() == Some(server_id.as_str())
                            })
                    })
            },
        );

        // 4. When Run pane was hidden (even with a background tab), CloseOnComplete
        //    re-hides the pane once its own tab finishes.
        view.update(cx, |app, cx| app.toggle_run_pane(cx));
        view.read_with(cx, |app, cx| assert!(!app.core.read(cx).run_pane_visible(&worktree)));
        let restore_marker = std::path::Path::new(&worktree).join("close-on-complete-3.txt");
        let restore_choice = ScriptChoice {
            source: "Custom",
            name: "Quick".to_owned(),
            script: Some(format!("echo ok > '{}'", restore_marker.display())),
            script_path: None,
            parameters: Vec::new(),
            output_behavior: ScriptOutputBehavior::CloseOnComplete,
        };
        view.update_in(cx, |app, window, cx| {
            app.run_script(worktree.clone(), restore_choice, window, cx);
        });
        eventually(cx, "close-on-complete restores previously hidden pane", |cx| {
            restore_marker.exists()
                && view.read_with(cx, |app, cx| {
                    let core = app.core.read(cx);
                    !core.run_pane_visible(&worktree)
                        && core.run_panes.get(&worktree).is_some_and(|pane| {
                            pane.tabs.len() == 1 && pane.tabs[0].id == server_id
                        })
                })
        });

        // 5. Stopping a CloseOnComplete script leaves its tab open.
        let stop_choice = ScriptChoice {
            source: "Custom",
            name: "Long".to_owned(),
            script: Some("echo started-long; sleep 30".to_owned()),
            script_path: None,
            parameters: Vec::new(),
            output_behavior: ScriptOutputBehavior::CloseOnComplete,
        };
        let stop_tab_id = view
            .update_in(cx, |app, _, cx| {
                app.start_script(worktree.clone(), stop_choice, BTreeMap::new(), cx)
            })
            .unwrap();
        eventually(cx, "long close-on-complete tab started", |cx| {
            output(&view, &worktree, cx).contains("started-long")
        });
        view.update(cx, |app, cx| app.stop_run_tab(&worktree, &stop_tab_id, cx));
        eventually(cx, "stopped close-on-complete tab stays open", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                core.run_pane_visible(&worktree)
                    && core
                        .run_tab(&worktree, &stop_tab_id)
                        .is_some_and(|tab| tab.view.read(cx).exit_code().is_some())
            })
        });
    }

    #[gpui_kit::test]
    fn notify_only_runs_without_raising_pane_and_notifies_on_success_and_failure(
        cx: &mut TestAppContext,
    ) {
        use tempest_core::attention::{Effect, notification_terminal};
        use tempest_core::config::NotificationsConfig;

        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = scratch.worktree.clone();
        let marker = std::path::Path::new(&worktree).join("notify-only-ok.txt");

        // 1. Succeeding NotifyOnly script never opens the Run pane, posts a completion
        //    notification that survives tab cleanup, and closes its tab.
        let ok_choice = ScriptChoice {
            source: "Custom",
            name: "Sync".to_owned(),
            script: Some(format!("echo synced > '{}'", marker.display())),
            script_path: None,
            parameters: Vec::new(),
            output_behavior: ScriptOutputBehavior::NotifyOnly,
        };
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| core.performed_effects.clear());
            app.run_script(worktree.clone(), ok_choice, window, cx);
        });
        eventually(cx, "notify-only script completes with notification and hidden pane", |cx| {
            marker.exists()
                && view.read_with(cx, |app, cx| {
                    let core = app.core.read(cx);
                    !core.run_pane_visible(&worktree)
                        && core.run_panes.get(&worktree).is_some_and(|pane| pane.tabs.is_empty())
                        && core.performed_effects.iter().any(
                            |effect| matches!(effect, Effect::Notify(n) if n.body == "Completed"),
                        )
                })
        });
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let posted = core
                .performed_effects
                .iter()
                .find_map(|effect| match effect {
                    Effect::Notify(n) => Some(n),
                    _ => None,
                })
                .expect("completion notification posted");
            assert_eq!(posted.title, "default · Sync");
            assert_eq!(posted.body, "Completed");
            assert_eq!(posted.terminal_id, None);
            assert!(
                !core.performed_effects.contains(&Effect::Withdraw(posted.identifier.clone())),
                "closing the completed background tab must not withdraw its banner"
            );
        });

        // 2. Failing NotifyOnly script still does not raise the Run pane, posts a
        //    failure notification linked to the kept tab, and clicking it reveals the tab.
        let fail_choice = ScriptChoice {
            source: "Custom",
            name: "Deploy".to_owned(),
            script: Some("echo deploy-failed-details; exit 5".to_owned()),
            script_path: None,
            parameters: Vec::new(),
            output_behavior: ScriptOutputBehavior::NotifyOnly,
        };
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| core.performed_effects.clear());
            app.run_script(worktree.clone(), fail_choice, window, cx);
        });
        eventually(
            cx,
            "failing notify-only script posts linked notification without raising pane",
            |cx| {
                view.read_with(cx, |app, cx| {
                    let core = app.core.read(cx);
                    !core.run_pane_visible(&worktree)
                    && core.run_panes.get(&worktree).is_some_and(|pane| pane.tabs.len() == 1)
                    && core.performed_effects.iter().any(|effect| {
                        matches!(effect, Effect::Notify(n) if n.body == "Failed (exit 5)")
                    })
                })
            },
        );
        let (fail_banner_id, fail_term_id) = view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let posted = core
                .performed_effects
                .iter()
                .find_map(|effect| match effect {
                    Effect::Notify(n) => Some(n),
                    _ => None,
                })
                .expect("failure notification posted");
            assert_eq!(posted.title, "default · Deploy");
            assert_eq!(posted.body, "Failed (exit 5)");
            let term = notification_terminal(&posted.identifier)
                .expect("failure banner links to its terminal")
                .to_owned();
            assert_eq!(core.run_panes[&worktree].tabs[0].terminal_id, term);
            (posted.identifier.clone(), term)
        });

        // Clicking the failure banner opens the Run pane to the failed tab and withdraws it.
        view.update_in(cx, |app, window, cx| {
            window.activate_window();
            app.core.update(cx, |core, _| core.performed_effects.clear());
            app.focus_terminal(fail_term_id.clone(), cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(core.run_pane_visible(&worktree), "clicking failure banner reveals Run pane");
            assert!(
                core.performed_effects.contains(&Effect::Withdraw(fail_banner_id.clone())),
                "revealing failed tab withdraws its banner: {:?}",
                core.performed_effects
            );
        });
        assert!(output(&view, &worktree, cx).contains("deploy-failed-details"));

        // 3. Respects notification silence while still running in the background.
        let silent_marker = std::path::Path::new(&worktree).join("notify-only-silent.txt");
        let silent_choice = ScriptChoice {
            source: "Custom",
            name: "Silent".to_owned(),
            script: Some(format!("echo quiet > '{}'", silent_marker.display())),
            script_path: None,
            parameters: Vec::new(),
            output_behavior: ScriptOutputBehavior::NotifyOnly,
        };
        view.update_in(cx, |app, window, cx| {
            app.toggle_run_pane(cx);
            app.core.update(cx, |core, _| {
                core.config.notifications =
                    Some(NotificationsConfig { silenced: Some(true), ..Default::default() });
                core.performed_effects.clear();
            });
            app.run_script(worktree.clone(), silent_choice, window, cx);
        });
        eventually(cx, "silenced notify-only script finishes without raising or notifying", |cx| {
            silent_marker.exists()
                && view.read_with(cx, |app, cx| {
                    let core = app.core.read(cx);
                    !core.run_pane_visible(&worktree)
                        && core
                            .run_panes
                            .get(&worktree)
                            .is_some_and(|pane| pane.tabs.iter().all(|t| t.label != "Silent"))
                })
        });
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(
                !core.performed_effects.iter().any(|e| matches!(e, Effect::Notify(_))),
                "silenced notifications must suppress NotifyOnly banners: {:?}",
                core.performed_effects
            );
        });
    }

    #[gpui_kit::test]
    fn overlapping_close_on_complete_runs_restore_a_previously_hidden_pane(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = scratch.worktree.clone();

        // Keep a server tab running in a hidden Run pane.
        let server = ScriptChoice {
            source: "Custom",
            name: "Server".to_owned(),
            script: Some("sleep 30".to_owned()),
            script_path: None,
            parameters: Vec::new(),
            output_behavior: ScriptOutputBehavior::KeepOpen,
        };
        view.update_in(cx, |app, window, cx| app.run_script(worktree.clone(), server, window, cx));
        eventually(cx, "server tab is running", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).run_panes.get(&worktree).is_some_and(|p| p.tabs.len() == 1)
            })
        });
        let server_id =
            view.read_with(cx, |app, cx| app.core.read(cx).run_panes[&worktree].tabs[0].id.clone());
        view.update(cx, |app, cx| app.toggle_run_pane(cx));
        view.read_with(cx, |app, cx| assert!(!app.core.read(cx).run_pane_visible(&worktree)));

        // Launch two overlapping CloseOnComplete scripts gated on marker files.
        let gate_a = std::path::Path::new(&worktree).join("gate-a");
        let gate_b = std::path::Path::new(&worktree).join("gate-b");
        let make_gated = |name: &str, gate: &std::path::Path| ScriptChoice {
            source: "Custom",
            name: name.to_owned(),
            script: Some(format!("while [ ! -f '{}' ]; do sleep 0.05; done", gate.display())),
            script_path: None,
            parameters: Vec::new(),
            output_behavior: ScriptOutputBehavior::CloseOnComplete,
        };
        let tab_a = view
            .update_in(cx, |app, _, cx| {
                app.start_script(worktree.clone(), make_gated("A", &gate_a), BTreeMap::new(), cx)
            })
            .unwrap();
        eventually(cx, "first CloseOnComplete tab opened the pane", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                core.run_pane_visible(&worktree) && core.run_tab(&worktree, &tab_a).is_some()
            })
        });
        let tab_b = view
            .update_in(cx, |app, _, cx| {
                app.start_script(worktree.clone(), make_gated("B", &gate_b), BTreeMap::new(), cx)
            })
            .unwrap();
        eventually(cx, "second overlapping CloseOnComplete tab started", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                core.run_pane_visible(&worktree) && core.run_tab(&worktree, &tab_b).is_some()
            })
        });

        // Finishing B first closes B while keeping the pane open for A.
        std::fs::write(&gate_b, "").unwrap();
        eventually(cx, "B closed while A stays visible", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                core.run_pane_visible(&worktree)
                    && core.run_tab(&worktree, &tab_b).is_none()
                    && core.run_tab(&worktree, &tab_a).is_some()
            })
        });

        // Finishing A closes A and restores the pane to hidden with Server intact.
        std::fs::write(&gate_a, "").unwrap();
        eventually(cx, "both temporary runs finished and hid the pane again", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                !core.run_pane_visible(&worktree)
                    && core
                        .run_panes
                        .get(&worktree)
                        .is_some_and(|pane| pane.tabs.len() == 1 && pane.tabs[0].id == server_id)
            })
        });

        // A retained failed CloseOnComplete tab hidden by the user does not block
        // a later CloseOnComplete run from re-hiding the pane.
        let fail_script = ScriptChoice {
            source: "Custom",
            name: "Fail".to_owned(),
            script: Some("exit 2".to_owned()),
            script_path: None,
            parameters: Vec::new(),
            output_behavior: ScriptOutputBehavior::CloseOnComplete,
        };
        let fail_tab = view
            .update_in(cx, |app, _, cx| {
                app.start_script(worktree.clone(), fail_script, BTreeMap::new(), cx)
            })
            .unwrap();
        eventually(cx, "failed CloseOnComplete tab stays open", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                core.run_pane_visible(&worktree)
                    && core
                        .run_tab(&worktree, &fail_tab)
                        .is_some_and(|t| t.view.read(cx).exit_code() == Some(Some(2)))
            })
        });
        view.update(cx, |app, cx| app.toggle_run_pane(cx));
        let ok_after_fail = ScriptChoice {
            source: "Custom",
            name: "QuickOk".to_owned(),
            script: Some("true".to_owned()),
            script_path: None,
            parameters: Vec::new(),
            output_behavior: ScriptOutputBehavior::CloseOnComplete,
        };
        let ok_tab = view
            .update_in(cx, |app, _, cx| {
                app.start_script(worktree.clone(), ok_after_fail, BTreeMap::new(), cx)
            })
            .unwrap();
        eventually(cx, "subsequent CloseOnComplete still re-hides pane", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                !core.run_pane_visible(&worktree) && core.run_tab(&worktree, &ok_tab).is_none()
            })
        });

        // Manually toggling the pane closed and open again while a CloseOnComplete
        // script is running clears its ownership so it will not hide the reopened pane.
        let gate_c = std::path::Path::new(&worktree).join("gate-c");
        let tab_c = view
            .update_in(cx, |app, _, cx| {
                app.start_script(worktree.clone(), make_gated("C", &gate_c), BTreeMap::new(), cx)
            })
            .unwrap();
        eventually(cx, "C opened the hidden pane", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                core.run_pane_visible(&worktree) && core.run_tab(&worktree, &tab_c).is_some()
            })
        });
        view.update(cx, |app, cx| {
            app.toggle_run_pane(cx);
            app.toggle_run_pane(cx);
        });
        std::fs::write(&gate_c, "").unwrap();
        eventually(cx, "C closes itself without hiding the user-reopened pane", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                core.run_pane_visible(&worktree) && core.run_tab(&worktree, &tab_c).is_none()
            })
        });
    }

    #[gpui_kit::test]
    fn notify_only_spawn_failure_posts_once_and_suppresses_when_stopped(cx: &mut TestAppContext) {
        use tempest_core::attention::Effect;

        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = scratch.worktree.clone();
        let choice = ScriptChoice {
            source: "Custom",
            name: "Bg".to_owned(),
            script: Some("sleep 30".to_owned()),
            script_path: None,
            parameters: Vec::new(),
            output_behavior: ScriptOutputBehavior::NotifyOnly,
        };
        let tab_id = view
            .update_in(cx, |app, _, cx| {
                app.start_script(worktree.clone(), choice.clone(), BTreeMap::new(), cx)
            })
            .unwrap();
        eventually(cx, "notify-only tab exists", |cx| {
            view.read_with(cx, |app, cx| app.core.read(cx).run_tab(&worktree, &tab_id).is_some())
        });
        let term_id = view.read_with(cx, |app, cx| {
            app.core.read(cx).run_tab(&worktree, &tab_id).unwrap().terminal_id.clone()
        });

        // SpawnFailed followed by Exited(None) (local PTY failure sequence) posts
        // only one banner without leaking the raw working directory path.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.performed_effects.clear();
                core.on_run_tab_spawn_failed(
                    &worktree,
                    &tab_id,
                    &term_id,
                    "No such file or directory: /Users/secret/path",
                    cx,
                );
                core.on_run_tab_exited(&worktree, &tab_id, &term_id, None, cx);
            });
        });
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let notices: Vec<_> = core
                .performed_effects
                .iter()
                .filter_map(|e| match e {
                    Effect::Notify(n) => Some(n.body.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(notices, vec!["Failed to start"]);
        });

        // A tab that was explicitly stopped before SpawnFailed posts no failure banner.
        let tab_id_2 = view
            .update_in(cx, |app, _, cx| {
                app.start_script(worktree.clone(), choice, BTreeMap::new(), cx)
            })
            .unwrap();
        eventually(cx, "second notify-only tab exists", |cx| {
            view.read_with(cx, |app, cx| app.core.read(cx).run_tab(&worktree, &tab_id_2).is_some())
        });
        let term_id_2 = view.read_with(cx, |app, cx| {
            app.core.read(cx).run_tab(&worktree, &tab_id_2).unwrap().terminal_id.clone()
        });
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.stop_run_tab(&worktree, &tab_id_2, cx);
                core.performed_effects.clear();
                core.on_run_tab_spawn_failed(
                    &worktree,
                    &tab_id_2,
                    &term_id_2,
                    "The script was stopped before it started.",
                    cx,
                );
                core.on_run_tab_exited(&worktree, &tab_id_2, &term_id_2, None, cx);
            });
        });
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(
                !core.performed_effects.iter().any(|e| matches!(e, Effect::Notify(_))),
                "stopped launch must not post a failure banner: {:?}",
                core.performed_effects
            );
        });
    }
}
