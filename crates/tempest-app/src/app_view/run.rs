//! Scripts, and the Run pane their output shows in: a panel under the
//! workspace's panes with a tab for each script that was started.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::component::input::InputState;
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, Entity, SharedString, Window, div, px};
use tempest_core::scripts::{self, Launch};
use tempest_core::usage;
use tempest_term::{SpawnOptions, TermSize, Terminal};

use super::AppView;
use super::dialogs::Dialog;
use crate::palette::{FileList, ScriptChoice};
use crate::terminal_view::{TerminalView, TerminalViewEvent};
use crate::theme;
use crate::vcs_view::button;

/// The height of the Run pane until its top edge is dragged: tempest2's default.
const HEIGHT: f32 = 280.;
/// How small and how large it can be dragged.
const MIN_HEIGHT: f32 = 80.;
const MAX_HEIGHT: f32 = 900.;

/// One script that was started.
pub(super) struct RunTab {
    id: String,
    label: String,
    /// What it was started with, to start it again.
    launch: Launch,
    view: Entity<TerminalView>,
}

/// A workspace's Run pane.
#[derive(Default)]
pub(super) struct RunPane {
    tabs: Vec<RunTab>,
    active: Option<String>,
    visible: bool,
    /// Set once the pane has been resized.
    height: Option<f32>,
}

impl AppView {
    /// Show or hide the Run pane of the workspace in front.
    pub(super) fn toggle_run_pane(&mut self, cx: &mut Context<Self>) {
        if let Some(path) = self.selected.clone() {
            let pane = self.run_panes.entry(path).or_default();
            pane.visible = !pane.visible;
            cx.notify();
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
        if let Some(pane) = self.selected.clone().and_then(|path| self.run_panes.get_mut(&path)) {
            // Dragging up makes the pane taller.
            let height = pane.height.unwrap_or(HEIGHT) - f32::from(event.position.y - last);
            pane.height = Some(height.clamp(MIN_HEIGHT, MAX_HEIGHT));
            self.run_pane_drag = Some(event.position.y);
            cx.notify();
        }
        true
    }

    pub(super) fn run_pane_visible(&self, workspace: &str) -> bool {
        self.run_panes.get(workspace).is_some_and(|pane| pane.visible)
    }

    /// "Run Script": the palette, choosing among the workspace's scripts,
    /// the repository's own and those its build files declare.
    pub(super) fn open_script_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.selected.clone() else {
            return;
        };
        let custom = self
            .workspaces
            .values()
            .flatten()
            .find(|workspace| workspace.path == root)
            .zip(self.manager.as_ref())
            .and_then(|(workspace, manager)| {
                manager.lock().repo_settings(&workspace.repo_path).custom_scripts
            })
            .unwrap_or_default();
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
            let dir = PathBuf::from(&root);
            let choices = cx
                .background_executor()
                .spawn(async move {
                    let mut choices: Vec<ScriptChoice> = custom
                        .into_iter()
                        .map(|script| ScriptChoice {
                            source: "Custom",
                            name: script.name,
                            script: Some(script.script).filter(|text| !text.is_empty()),
                            script_path: script.script_path,
                            parameters: script.parameters.unwrap_or_default(),
                        })
                        .collect();
                    let declared = [
                        ("package.json", scripts::package_scripts(&dir)),
                        ("Maven", scripts::maven_scripts(&dir)),
                        ("Gradle", scripts::gradle_scripts(&dir)),
                    ];
                    for (source, found) in declared {
                        choices.extend(found.into_iter().map(|script| ScriptChoice {
                            source,
                            name: script.name,
                            script: Some(script.command),
                            script_path: None,
                            parameters: Vec::new(),
                        }));
                    }
                    choices
                })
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
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Run a script in the workspace, asking for its parameters first if
    /// it has any.
    pub(super) fn run_script(
        &mut self,
        workspace: String,
        choice: ScriptChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if choice.parameters.is_empty() {
            return self.start_script(workspace, choice, BTreeMap::new(), cx);
        }
        let values = choice
            .parameters
            .iter()
            .map(|parameter| {
                let name = parameter.name.clone();
                cx.new(|cx| InputState::new(window, cx).placeholder(name))
            })
            .collect();
        self.open_dialog(Dialog::ScriptParameters { workspace, choice, values }, window, cx);
    }

    /// Start a script in a new tab of the workspace's Run pane.
    pub(super) fn start_script(
        &mut self,
        workspace_path: String,
        choice: ScriptChoice,
        parameters: BTreeMap<String, String>,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) =
            self.workspaces.values().flatten().find(|w| w.path == workspace_path).cloned()
        else {
            return;
        };
        let manager = self.manager.clone();
        cx.spawn(async move |this, cx| {
            // The remotes are asked of git the first time.
            let repo_path = workspace.repo_path.clone();
            let remotes = cx
                .background_executor()
                .spawn(async move {
                    manager
                        .map(|manager| manager.lock().remote_repos(&repo_path))
                        .unwrap_or_default()
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let launch = scripts::launch(
                    &workspace.path,
                    &workspace.name,
                    &remotes,
                    choice.script.as_deref(),
                    choice.script_path.as_deref(),
                    &parameters,
                );
                let Some(launch) = launch else {
                    this.notice = Some(format!("{} has nothing to run", choice.name));
                    return cx.notify();
                };
                this.run_counter += 1;
                let id = format!("run-{}", this.run_counter);
                match this.spawn_run_terminal(&workspace.path, &id, &launch, cx) {
                    Some(view) => {
                        let pane = this.run_panes.entry(workspace.path.clone()).or_default();
                        pane.tabs.push(RunTab { id: id.clone(), label: choice.name, launch, view });
                        pane.active = Some(id);
                        pane.visible = true;
                    }
                    None => this.notice = Some(format!("Could not start {}", choice.name)),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// A terminal running a script. It belongs to the app: closing its tab,
    /// or the app, ends the script.
    fn spawn_run_terminal(
        &mut self,
        workspace: &str,
        tab_id: &str,
        launch: &Launch,
        cx: &mut Context<Self>,
    ) -> Option<Entity<TerminalView>> {
        let options = SpawnOptions {
            command: launch.command.clone(),
            env: launch.env.clone().into_iter().collect(),
            cwd: Some(PathBuf::from(&launch.cwd)),
            ..Default::default()
        };
        let (terminal, events) = Terminal::spawn(options, TermSize::new(120, 14)).ok()?;
        let view = cx.new(|cx| TerminalView::new(terminal, events, cx));
        let (workspace, tab_id) = (workspace.to_owned(), tab_id.to_owned());
        cx.subscribe(&view, move |this, view, event: &TerminalViewEvent, cx| {
            // A key pressed after the script has ended closes its tab,
            // unless the tab has been given a new run since.
            if *event == TerminalViewEvent::CloseRequested
                && this.run_tab(&workspace, &tab_id).is_some_and(|tab| tab.view == view)
            {
                this.close_run_tab(&workspace, &tab_id, cx);
            }
        })
        .detach();
        Some(view)
    }

    fn run_tab(&self, workspace: &str, tab_id: &str) -> Option<&RunTab> {
        self.run_panes.get(workspace)?.tabs.iter().find(|tab| tab.id == tab_id)
    }

    /// Close a tab of the Run pane, ending its script.
    fn close_run_tab(&mut self, workspace: &str, tab_id: &str, cx: &mut Context<Self>) {
        let Some(pane) = self.run_panes.get_mut(workspace) else {
            return;
        };
        pane.tabs.retain(|tab| tab.id != tab_id);
        if pane.active.as_deref() == Some(tab_id) {
            pane.active = pane.tabs.last().map(|tab| tab.id.clone());
        }
        cx.notify();
    }

    /// End a tab's script, leaving what it printed.
    fn stop_run_tab(&mut self, workspace: &str, tab_id: &str, cx: &mut Context<Self>) {
        if let Some(tab) = self.run_tab(workspace, tab_id) {
            tab.view.read(cx).terminal().kill();
        }
    }

    /// Run a tab's script again, from the start.
    fn restart_run_tab(&mut self, workspace: &str, tab_id: &str, cx: &mut Context<Self>) {
        let Some(launch) = self.run_tab(workspace, tab_id).map(|tab| tab.launch.clone()) else {
            return;
        };
        let view = self.spawn_run_terminal(workspace, tab_id, &launch, cx);
        let tab = self
            .run_panes
            .get_mut(workspace)
            .and_then(|pane| pane.tabs.iter_mut().find(|tab| tab.id == tab_id));
        if let (Some(tab), Some(view)) = (tab, view) {
            // Dropping the old terminal ends the old run.
            tab.view = view;
        }
        cx.notify();
    }

    /// The Run pane of a workspace, when it is showing.
    pub(super) fn render_run_pane(
        &self,
        workspace: &str,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let pane = self.run_panes.get(workspace).filter(|pane| pane.visible)?;
        let active = pane.tabs.iter().find(|tab| Some(&tab.id) == pane.active.as_ref());
        let running = |tab: &RunTab| tab.view.read(cx).exit_code().is_none();
        let path = workspace.to_owned();

        let mut toolbar =
            div()
                .h(px(28.))
                .flex_none()
                .px_2()
                .flex()
                .items_center()
                .gap_1()
                .border_b_1()
                .border_color(theme::surface0())
                .child(div().mr_2().text_size(px(12.)).text_color(theme::subtext()).child("Run"))
                .child(button("run-new", "Run Script…").on_click(
                    cx.listener(|this, _, window, cx| this.open_script_palette(window, cx)),
                ));
        if let Some(tab) = active {
            let (workspace, id) = (path.clone(), tab.id.clone());
            toolbar = toolbar.child(button("run-restart", "Restart").on_click(
                cx.listener(move |this, _, _, cx| this.restart_run_tab(&workspace, &id, cx)),
            ));
            if running(tab) {
                let (workspace, id) = (path.clone(), tab.id.clone());
                toolbar = toolbar.child(button("run-stop", "Stop").on_click(
                    cx.listener(move |this, _, _, cx| this.stop_run_tab(&workspace, &id, cx)),
                ));
            }
        }
        let toolbar = toolbar.child(div().flex_1()).child(
            button("run-hide", "Hide")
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
        for tab in &pane.tabs {
            let selected = Some(&tab.id) == pane.active.as_ref();
            let exit = tab.view.read(cx).exit_code();
            // Running, ended well, or ended badly.
            let dot = match exit {
                None => theme::green(),
                Some(Some(0)) => theme::overlay(),
                Some(_) => theme::red(),
            };
            let (select_in, select_id) = (path.clone(), tab.id.clone());
            let (close_in, close_id) = (path.clone(), tab.id.clone());
            tabs = tabs.child(
                div()
                    .id(SharedString::from(format!("run-tab-{}", tab.id)))
                    .h_full()
                    .px_3()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(12.))
                    .cursor_pointer()
                    .text_color(if selected { theme::text() } else { theme::overlay() })
                    .when(selected, |tab| tab.bg(theme::surface0()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(pane) = this.run_panes.get_mut(&select_in) {
                            pane.active = Some(select_id.clone());
                            cx.notify();
                        }
                    }))
                    .child(div().size(px(6.)).rounded_full().bg(dot))
                    .child(tab.label.clone())
                    .child(
                        div()
                            .id(SharedString::from(format!("run-tab-close-{}", tab.id)))
                            .text_color(theme::overlay())
                            .hover(|style| style.text_color(theme::text()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.close_run_tab(&close_in, &close_id, cx);
                            }))
                            .child("×"),
                    ),
            );
        }

        let body: AnyElement = match active {
            Some(tab) => tab.view.clone().into_any_element(),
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
                .h(px(pane.height.unwrap_or(HEIGHT)))
                .w_full()
                .flex_none()
                .flex()
                .flex_col()
                .bg(theme::base())
                // The top edge, to drag.
                .child(
                    div()
                        .id("run-pane-edge")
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

    /// Keep today's usage up to date: look once a minute, and fetch when
    /// what is known is five minutes old or from another day.
    pub(super) fn watch_usage(&mut self, cx: &mut Context<Self>) {
        let state_file = self.paths.ccusage_state_file();
        cx.spawn(async move |this, cx| {
            let service = Arc::new(parking_lot::Mutex::new(None::<usage::Service>));
            loop {
                let service = service.clone();
                let state_file = state_file.clone();
                let shown = cx
                    .background_executor()
                    .spawn(async move {
                        let today = usage::today_string()?;
                        let mut slot = service.lock();
                        let service = slot.get_or_insert_with(|| usage::Service::load(&state_file));
                        let now = tempest_core::time::now_ms();
                        if service.is_due(&today, now) {
                            let resolver = tempest_core::config::PathResolver::default();
                            let merged = match usage::ccusage_command(&resolver) {
                                Some(command) => usage::fetch(
                                    &|arguments| {
                                        usage::run_for_output(
                                            &command,
                                            arguments,
                                            resolver.search_path(),
                                        )
                                    },
                                    &today,
                                    service.previous(&today).as_ref(),
                                ),
                                None => return Some(service.current(&today)),
                            };
                            service.store(&today, merged, tempest_core::time::now_ms());
                        }
                        Some(service.current(&today))
                    })
                    .await;
                let alive = this.update(cx, |this, cx| {
                    if shown.is_some() && this.usage != shown {
                        this.usage = shown;
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
                cx.background_executor().timer(std::time::Duration::from_secs(60)).await;
            }
        })
        .detach();
    }

    /// The footer: usage today across every agent, and Claude's in the
    /// workspace in front. Absent until there is something to show.
    pub(super) fn render_footer(&self) -> Option<AnyElement> {
        let shown = self.usage.as_ref()?;
        let today = shown.data.daily_totals?;
        let project = self
            .selected
            .as_ref()
            .and_then(|path| shown.data.project_breakdowns.get(&usage::project_slug(path)));
        let stale = shown.is_stale;
        let pill = |label: &'static str, tokens: &usage::UsageTokens| {
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .when(stale, |pill| pill.opacity(0.6))
                .child(div().text_size(px(10.)).text_color(theme::overlay()).child(label))
                .child(usage::format_cost(tokens.total_cost))
                .child(
                    div()
                        .text_color(theme::overlay())
                        .child(format!("{} tokens", usage::format_tokens(tokens.total_tokens))),
                )
        };
        // The agents behind today's figure, dearest first.
        let agents = usage::sort_agent_breakdowns(&shown.data.agent_breakdowns);
        let shares = (agents.len() > 1).then(|| {
            agents
                .iter()
                .map(|(name, tokens)| format!("{name} {}", usage::format_cost(tokens.total_cost)))
                .collect::<Vec<_>>()
                .join(" · ")
        });
        Some(
            div()
                .h(px(24.))
                .w_full()
                .flex_none()
                .px_3()
                .flex()
                .items_center()
                .gap_4()
                .border_t_1()
                .border_color(theme::surface0())
                .text_size(px(11.))
                .text_color(theme::subtext())
                .child(div().flex_1())
                .children(
                    shares
                        .map(|shares| div().truncate().text_color(theme::overlay()).child(shares)),
                )
                .child(pill("TODAY", &today))
                .children(project.map(|project| pill("PROJECT", project)))
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{TestAppContext, VisualTestContext};
    use std::time::{Duration, Instant};
    use tempest_core::config::{PathResolver, Paths};
    use tempest_core::workspace::WorkspaceManager;

    /// Wait for something that background work brings about.
    fn eventually(
        cx: &mut VisualTestContext,
        what: &str,
        mut done: impl FnMut(&mut VisualTestContext) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            cx.run_until_parked();
            if done(cx) {
                return;
            }
            assert!(Instant::now() < deadline, "never happened: {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn output(view: &Entity<AppView>, workspace: &str, cx: &mut VisualTestContext) -> String {
        view.read_with(cx, |app, cx| {
            let pane = &app.run_panes[workspace];
            let tab = pane.tabs.iter().find(|tab| Some(&tab.id) == pane.active.as_ref()).unwrap();
            let snapshot = tab.view.read(cx).terminal().snapshot();
            snapshot.runs.iter().map(|run| run.text.as_str()).collect::<Vec<_>>().join(" ")
        })
    }

    #[gpui_kit::test]
    fn a_script_runs_in_the_run_pane_and_can_be_run_again(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let (config, repo) = (dir.path().join("config"), dir.path().join("repo"));
        std::fs::create_dir_all(&config).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        let git = std::process::Command::new("git")
            .args(["init", "-q", "-b", "main"])
            .current_dir(&repo)
            .status()
            .unwrap();
        assert!(git.success());
        std::fs::write(
            config.join("config.json"),
            r#"{"workspaceRoot":"/tmp","defaultPaneKind":"history-viewer"}"#,
        )
        .unwrap();
        let paths = Paths::new(&config);
        let workspace = {
            let mut manager =
                WorkspaceManager::load(paths.clone(), PathResolver::default(), &|_| false);
            let added = manager.add_repo(&repo.to_string_lossy()).unwrap();
            manager.workspaces(&added.id)[0].path.clone()
        };

        let (view, cx) =
            cx.add_window_view(|window, cx| AppView::with_paths(paths, false, window, cx));
        eventually(cx, "the repository is listed", |cx| {
            view.read_with(cx, |app, _| !app.repos.is_empty())
        });
        view.update_in(cx, |app, window, cx| app.select_workspace(&workspace, window, cx));

        // A script with a parameter asks for it first.
        let choice = ScriptChoice {
            source: "Custom",
            name: "greet".to_owned(),
            script: Some("echo \"hello $WHO from $WORKSPACE_NAME\"; sleep 30".to_owned()),
            script_path: None,
            parameters: vec![tempest_core::config::ScriptParameter {
                name: "WHO".to_owned(),
                display_name: "Who".to_owned(),
            }],
        };
        view.update_in(cx, |app, window, cx| app.run_script(workspace.clone(), choice, window, cx));
        cx.run_until_parked();
        cx.simulate_input("tester");
        cx.simulate_keystrokes("enter");
        eventually(cx, "the script prints", |cx| {
            view.read_with(cx, |app, _| app.run_pane_visible(&workspace))
                && output(&view, &workspace, cx).contains("hello tester from default")
        });
        let tab = view.read_with(cx, |app, cx| {
            let tab = &app.run_panes[&workspace].tabs[0];
            assert_eq!(tab.label, "greet");
            assert_eq!(tab.view.read(cx).exit_code(), None);
            tab.id.clone()
        });

        // Stop ends it and leaves what it printed.
        view.update_in(cx, |app, _, cx| app.stop_run_tab(&workspace, &tab, cx));
        eventually(cx, "the script has ended", |cx| {
            view.read_with(cx, |app, cx| {
                app.run_panes[&workspace].tabs[0].view.read(cx).exit_code().is_some()
            })
        });
        assert!(output(&view, &workspace, cx).contains("hello tester"));

        // Restart runs it again, in the same tab, with the same parameter.
        view.update_in(cx, |app, _, cx| app.restart_run_tab(&workspace, &tab, cx));
        eventually(cx, "the script prints again", |cx| {
            view.read_with(cx, |app, cx| {
                app.run_panes[&workspace].tabs[0].view.read(cx).exit_code().is_none()
            }) && output(&view, &workspace, cx).contains("hello tester from default")
        });
        view.read_with(cx, |app, _| assert_eq!(app.run_panes[&workspace].tabs.len(), 1));

        // Closing the tab leaves the pane open and empty.
        view.update_in(cx, |app, _, cx| app.close_run_tab(&workspace, &tab, cx));
        view.read_with(cx, |app, _| {
            let pane = &app.run_panes[&workspace];
            assert!(pane.tabs.is_empty() && pane.active.is_none() && pane.visible);
        });
    }
}
