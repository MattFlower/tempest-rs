//! Other machines, reached over ssh: herdr-core's `machine`s, the folders
//! on them that the user works in, and the terminals and agents that run
//! there. A folder on a host is a workspace whose path is
//! `ssh://<machine>/<path there>` (`tempest_core::hosts`); what needs the
//! folder's files here (the file tree, the editor, Git, scripts) is not
//! offered for it.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::InputState;
use gpui_kit::component::menu::{DropdownMenu, PopupMenu, PopupMenuItem};
use gpui_kit::component::setting::{SettingGroup, SettingItem, SettingPage};
use gpui_kit::component::{Icon, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, Entity, Hsla, SharedString, WeakEntity, Window, div, px};
use parking_lot::Mutex;
use tempest_core::config::PathResolver;
use tempest_core::hosts::{self, HostFolder};
use tempest_core::pane::PaneTab;
use tempest_core::types::PaneTabKind;
use tempest_hc::Machine;
use tempest_term::hosted::OpenSpec;
use tempest_term::{TermSize, TerminalEvent};

use super::chrome::tab_icon;
use super::dialogs::Dialog;
use super::{AppView, TerminalView, TerminalViewEvent};
use crate::theme;

/// How often herdr-core is asked which machines it has a line to.
const MACHINES_EVERY: Duration = Duration::from_secs(3);
/// How long a question put to another machine may take.
const ASK_WITHIN: Duration = Duration::from_secs(20);

/// What can be opened in a folder on a host: what runs there, and the
/// views that need nothing of the folder's files.
const HOST_ITEMS: [(&str, PaneTabKind, bool); 11] = [
    ("Terminal", PaneTabKind::Shell, false),
    ("Claude", PaneTabKind::Claude, false),
    ("Claude (Continue)", PaneTabKind::Claude, true),
    ("Pi", PaneTabKind::Pi, false),
    ("Pi (Continue)", PaneTabKind::Pi, true),
    ("Codex", PaneTabKind::Codex, false),
    ("Codex (Continue)", PaneTabKind::Codex, true),
    ("Antigravity", PaneTabKind::Antigravity, false),
    ("Antigravity (Continue)", PaneTabKind::Antigravity, true),
    ("Browser", PaneTabKind::Browser, false),
    ("Chat History", PaneTabKind::HistoryViewer, false),
];

/// The commands that need the workspace's files on this machine.
const LOCAL_ONLY: [&str; 18] = [
    "session-panel.toggle",
    "open-repo-in-browser",
    "view-pr-in-browser",
    "pr.create",
    "pr.link",
    "pr.review",
    "palette.files",
    "palette.recent-files",
    "run-script",
    "run-pane.toggle",
    "find-in-files",
    "vcs-view",
    "vcs.refresh",
    "open-with-neovim",
    "open-with-monaco",
    "sidebar.files",
    "open-plan",
    "open-workspace-claude-settings",
];

fn state_color(machine: Option<&Machine>) -> Hsla {
    match machine.map(|machine| machine.state.as_str()) {
        Some("connected") => theme::green(),
        Some("connecting") => theme::yellow(),
        Some("needs_login") => theme::mauve(),
        _ => theme::red(),
    }
}

/// A machine's line in a few words.
pub(super) fn state_words(machine: &Machine) -> String {
    match machine.state.as_str() {
        "connected" => "Connected".to_owned(),
        "connecting" => "Connecting…".to_owned(),
        "needs_login" => "Needs a password or a code".to_owned(),
        _ => machine.why.clone().unwrap_or_else(|| "Out of reach".to_owned()),
    }
}

/// What to say when a host could not be added, and whether copying
/// herdr-core there would help.
fn add_failure(error: &tempest_hc::HcError, target: &str) -> (String, bool) {
    match error.kind() {
        Some("hc_missing") => (
            format!(
                "{target} has no herdr-core (hc), which keeps the terminals there. Tempest can copy it over."
            ),
            true,
        ),
        Some("incompatible") => (
            format!(
                "The herdr-core on {target} is too old for this one. Tempest can replace it; what runs there keeps running."
            ),
            true,
        ),
        Some("already_added") => (format!("{target} is already one of the hosts."), false),
        Some("name_taken") => ("Another host already has that name.".to_owned(), false),
        _ => (error.to_string(), false),
    }
}

impl AppView {
    /// The machine and the folder there, when the selected workspace is
    /// on a host.
    pub(super) fn selected_host(&self) -> Option<(String, String)> {
        let (machine, there) = hosts::parse_host_path(self.selected.as_deref()?)?;
        Some((machine.to_owned(), there.to_owned()))
    }

    /// Whether a command cannot be carried out for the selected workspace
    /// because it is on a host; says so if it cannot.
    pub(super) fn refused_on_host(&mut self, command_id: &str, cx: &mut Context<Self>) -> bool {
        if self.selected_host().is_none() || !LOCAL_ONLY.contains(&command_id) {
            return false;
        }
        self.notice = Some(
            "Not available yet for a folder on another machine: its files are not here.".to_owned(),
        );
        cx.notify();
        true
    }

    /// The paths of the folders on hosts, as workspaces.
    pub(super) fn host_workspace_paths(&self) -> Vec<String> {
        self.host_folders.folders.iter().map(HostFolder::workspace_path).collect()
    }

    /// Keep asking herdr-core which machines it has, and whether it has
    /// a line to each.
    pub(super) fn watch_machines(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                // The connection of the moment: after herdr-core has been
                // reconnected to, the one from before answers nothing.
                let Ok(host) = this.update(cx, |this, _| this.host.clone()) else {
                    return;
                };
                if let Some(host) = host {
                    let machines = cx
                        .background_executor()
                        .spawn(async move { host.client().machines() })
                        .await;
                    let alive = this.update(cx, |this, cx| {
                        if let Ok(machines) = machines
                            && machines != this.machines
                        {
                            this.machines = machines;
                            cx.notify();
                        }
                    });
                    if alive.is_err() {
                        return;
                    }
                }
                cx.background_executor().timer(MACHINES_EVERY).await;
            }
        })
        .detach();
    }

    /// Ask again now: after a host was added, dialled or forgotten.
    fn refresh_machines(&mut self, cx: &mut Context<Self>) {
        let Some(host) = self.host.clone() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let machines =
                cx.background_executor().spawn(async move { host.client().machines() }).await;
            let _ = this.update(cx, |this, cx| {
                if let Ok(machines) = machines {
                    this.machines = machines;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn save_host_folders(&mut self, cx: &mut Context<Self>) {
        // Each save writes the whole file, on another thread. They are
        // numbered so that an earlier one, arriving late, does not put
        // back what a later one took out.
        static ASKED: AtomicU64 = AtomicU64::new(0);
        static WRITTEN: Mutex<u64> = Mutex::new(0);
        let number = ASKED.fetch_add(1, Ordering::SeqCst) + 1;
        let (folders, paths) = (self.host_folders.clone(), self.paths.clone());
        cx.background_executor()
            .spawn(async move {
                let mut written = WRITTEN.lock();
                if *written > number {
                    return;
                }
                match folders.save(&paths) {
                    Ok(()) => *written = number,
                    Err(error) => {
                        eprintln!("tempest: could not save the folders on hosts: {error}")
                    }
                }
            })
            .detach();
    }

    /// The terminal of a tab in a folder on a host. The program is the
    /// machine's own shell, or the agent as it is installed there; it is
    /// given nothing of this machine's.
    pub(super) fn host_terminal_for(
        &mut self,
        tab: &PaneTab,
        id: &str,
        workspace_path: &str,
        cx: &mut Context<Self>,
    ) -> Option<Entity<TerminalView>> {
        let (machine, there) = hosts::parse_host_path(workspace_path)?;
        // Where the shell last was, if it said; else the folder.
        let cwd = tab.shell_cwd.clone().unwrap_or_else(|| there.to_owned());
        let (kind, command) = match tab.kind {
            PaneTabKind::Shell => ("shell", Vec::new()),
            PaneTabKind::Claude
            | PaneTabKind::Codex
            | PaneTabKind::Pi
            | PaneTabKind::Antigravity => {
                let (kind, configured) = match tab.kind {
                    PaneTabKind::Claude => ("claude", Some(&self.config.claude_args)),
                    PaneTabKind::Codex => ("codex", self.config.codex_args.as_ref()),
                    PaneTabKind::Pi => ("pi", self.config.pi_args.as_ref()),
                    _ => ("antigravity", self.config.antigravity_args.as_ref()),
                };
                let resume = tab.resume || tab.session_id.is_some();
                let configured = configured.map(Vec::as_slice).unwrap_or_default();
                (kind, hosts::agent_command(kind, resume, configured, Some(&cwd))?)
            }
            _ => return None,
        };
        let Some(host) = self.host.clone() else {
            self.tab_errors.entry(tab.id.clone()).or_insert_with(|| {
                "A terminal on another machine needs herdr-core (hc), which is not running here."
                    .to_owned()
            });
            return None;
        };
        let size = TermSize::new(120, 40);
        let spec = OpenSpec {
            terminal_id: id.to_owned(),
            command,
            cwd: Some(cwd),
            env: BTreeMap::from([
                ("TERM".to_owned(), "xterm-256color".to_owned()),
                ("COLORTERM".to_owned(), "truecolor".to_owned()),
                ("TERM_PROGRAM".to_owned(), "tempest".to_owned()),
                ("TERM_PROGRAM_VERSION".to_owned(), env!("CARGO_PKG_VERSION").to_owned()),
            ]),
            workspace: workspace_path.to_owned(),
            kind: kind.to_owned(),
            labels: if kind == "shell" {
                BTreeMap::new()
            } else {
                BTreeMap::from([
                    (tempest_hc::labels::LABEL.to_owned(), tab.label.clone()),
                    (tempest_hc::labels::HOOKS.to_owned(), "0".to_owned()),
                ])
            },
            machine: Some(machine.to_owned()),
            restored: None,
        };
        let (terminal, events): (_, futures::channel::mpsc::UnboundedReceiver<TerminalEvent>) =
            host.open(spec, size);
        let view = cx.new(|cx| TerminalView::new(terminal, events, cx));
        let terminal_id = id.to_owned();
        cx.subscribe(&view, move |this, _, event: &TerminalViewEvent, cx| {
            this.on_terminal_event(&terminal_id, event, cx)
        })
        .detach();
        self.terminals.insert(id.to_owned(), view.clone());
        Some(view)
    }

    /// The hosts and their folders, under the repositories in the sidebar.
    pub(super) fn render_hosts(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut rows: Vec<AnyElement> = Vec::new();
        // A folder whose machine herdr-core no longer has is still shown,
        // so that it can be taken out.
        let mut names: Vec<String> =
            self.machines.iter().map(|machine| machine.name.clone()).collect();
        for folder in &self.host_folders.folders {
            if !names.contains(&folder.machine) {
                names.push(folder.machine.clone());
            }
        }
        if names.is_empty() {
            return rows;
        }
        rows.push(
            div()
                .mt_3()
                .px_2()
                .h(px(20.))
                .flex()
                .items_center()
                .text_size(px(10.))
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(theme::overlay())
                .child("HOSTS")
                .into_any_element(),
        );
        for name in names {
            let machine = self.machines.iter().find(|machine| machine.name == name);
            let group = SharedString::from(format!("host-row-{name}"));
            let words = match machine {
                Some(machine) => state_words(machine),
                None => "No longer one of the hosts".to_owned(),
            };
            let add_to = name.clone();
            rows.push(
                div()
                    .id(SharedString::from(format!("host-{name}")))
                    .group(group.clone())
                    .h(px(28.))
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .rounded_md()
                    .text_color(theme::subtext())
                    .hover(|style| style.bg(theme::surface0()).text_color(theme::text()))
                    .tooltip({
                        let words = words.clone();
                        move |window, cx| {
                            gpui_kit::component::tooltip::Tooltip::new(words.clone())
                                .build(window, cx)
                        }
                    })
                    .child(
                        div()
                            .w(px(12.))
                            .flex()
                            .justify_center()
                            .child(div().size(px(7.)).rounded_full().bg(state_color(machine))),
                    )
                    .child(Icon::new(IconName::Globe).with_size(px(14.)))
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_size(px(11.))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child(name.to_uppercase()),
                    )
                    .when(machine.is_some(), |row| {
                        row.child(
                            div()
                                .id(SharedString::from(format!("host-add-folder-{name}")))
                                .size(px(20.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_sm()
                                .text_color(theme::overlay())
                                .invisible()
                                .group_hover(group, |style| style.visible())
                                .hover(|style| {
                                    style.bg(theme::surface1()).text_color(theme::text())
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.open_add_host_folder(&add_to, window, cx);
                                }))
                                .child(Icon::new(IconName::Plus).with_size(px(12.))),
                        )
                    })
                    .into_any_element(),
            );
            for folder in self.host_folders.of(&name) {
                rows.push(self.render_host_folder(folder, cx));
            }
        }
        rows
    }

    fn render_host_folder(&self, folder: &HostFolder, cx: &mut Context<Self>) -> AnyElement {
        let path = folder.workspace_path();
        let selected = self.selected.as_deref() == Some(path.as_str());
        let activity = self
            .workspace_activity(&path)
            .filter(|activity| *activity != tempest_core::attention::Activity::Idle);
        let group = SharedString::from(format!("host-folder-{path}"));
        let (select, remove) = (path.clone(), path.clone());
        div()
            .id(SharedString::from(format!("host-folder-{path}")))
            .group(group.clone())
            .relative()
            .pl(px(26.))
            .pr_2()
            .py_1()
            .flex()
            .items_start()
            .gap_1p5()
            .rounded_md()
            .cursor_pointer()
            .when(selected, |row| {
                row.bg(theme::surface0()).child(
                    div()
                        .absolute()
                        .left_0()
                        .top_1()
                        .bottom_1()
                        .w(px(2.))
                        .rounded_r_sm()
                        .bg(theme::blue()),
                )
            })
            .hover(|style| style.bg(theme::surface0()))
            .on_click(
                cx.listener(move |this, _, window, cx| this.select_workspace(&select, window, cx)),
            )
            .child(
                div()
                    .w(px(14.))
                    .h(px(18.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(match activity {
                        Some(activity) => div()
                            .size(px(7.))
                            .rounded_full()
                            .bg(super::agents::activity_color(activity)),
                        None => div()
                            .size(px(7.))
                            .rounded_full()
                            .border_1()
                            .border_color(theme::surface1()),
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .h(px(18.))
                            .flex()
                            .items_center()
                            .text_size(px(13.))
                            .text_color(if selected { theme::text() } else { theme::subtext1() })
                            .child(div().flex_1().truncate().child(folder.name.clone())),
                    )
                    .child(
                        div()
                            .h(px(16.))
                            .flex()
                            .items_center()
                            .text_size(px(11.))
                            .text_color(theme::overlay())
                            .child(div().truncate().child(folder.path.clone())),
                    ),
            )
            .child(
                div()
                    .id(SharedString::from(format!("host-folder-remove-{path}")))
                    .size(px(18.))
                    .flex_none()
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
                        this.remove_host_folder(&remove, window, cx);
                    }))
                    .child(Icon::new(IconName::X).with_size(px(11.))),
            )
            .into_any_element()
    }

    /// The bar above the panes of a folder on a host: what it is, where,
    /// and whether there is a line to it.
    pub(super) fn render_host_toolbar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let path = self.selected.clone()?;
        let (machine_name, there) = self.selected_host()?;
        let folder = self.host_folders.find(&path);
        let machine = self.machines.iter().find(|machine| machine.name == machine_name);
        let view = cx.entity().downgrade();
        let menu_of = |split: bool| {
            let view = view.clone();
            move |mut menu: PopupMenu, _: &mut Window, _: &mut Context<PopupMenu>| {
                for (index, (label, kind, resume)) in HOST_ITEMS.into_iter().enumerate() {
                    if index == 9 {
                        menu = menu.separator();
                    }
                    let view = view.clone();
                    menu = menu.item(
                        PopupMenuItem::new(label).icon(Icon::new(tab_icon(kind))).on_click(
                            move |_, window, cx| {
                                let view = view.clone();
                                window.defer(cx, move |window, cx| {
                                    let _ = view.update(cx, |this, cx| {
                                        this.open_tab_of_kind(kind, resume, split, window, cx)
                                    });
                                });
                            },
                        ),
                    );
                }
                menu
            }
        };
        let tool = |id: &'static str, icon: IconName, label: &'static str| {
            Button::new(id).ghost().xsmall().icon(icon).label(label).dropdown_caret(true)
        };
        let words = match machine {
            Some(machine) => state_words(machine),
            None => "No longer one of the hosts".to_owned(),
        };
        let left = div()
            .flex()
            .items_center()
            .gap_2()
            .min_w_0()
            .child(
                div()
                    .text_size(px(12.))
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .truncate()
                    .child(folder.map_or(there.clone(), |folder| folder.name.clone())),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .text_size(px(11.))
                    .text_color(theme::overlay())
                    .child(Icon::new(IconName::Globe).with_size(px(11.)))
                    .child(format!("{machine_name}:{there}")),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .text_size(px(11.))
                    .text_color(theme::subtext())
                    .child(div().size(px(7.)).rounded_full().bg(state_color(machine)))
                    .child(div().truncate().child(words)),
            );
        let right = div()
            .flex()
            .items_center()
            .gap_1()
            .child(tool("host-toolbar-new", IconName::Plus, "New").dropdown_menu(menu_of(false)))
            .child(
                tool("host-toolbar-split", IconName::Columns2, "Split")
                    .dropdown_menu(menu_of(true)),
            );
        Some(
            div()
                .h(px(30.))
                .w_full()
                .flex_none()
                .px_3()
                .flex()
                .items_center()
                .gap_3()
                .bg(theme::mantle())
                .border_b_1()
                .border_color(theme::surface0())
                .child(left)
                .child(div().flex_1())
                .child(right)
                .into_any_element(),
        )
    }

    /// Ask which machine to add. The host aliases of `~/.ssh/config` are
    /// offered; anything ssh takes as a destination can be typed.
    pub(super) fn open_add_host(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.host.is_none() {
            self.notice = Some(
                "Hosts need herdr-core (hc), which keeps terminals running here and there. It is not running."
                    .to_owned(),
            );
            cx.notify();
            return;
        }
        let target =
            cx.new(|cx| InputState::new(window, cx).placeholder("vps, me@10.0.0.7, me@host:2222"));
        self.open_dialog(
            Dialog::AddHost { target, aliases: Vec::new(), install: false },
            window,
            cx,
        );
        cx.spawn(async move |this, cx| {
            let aliases = cx
                .background_executor()
                .spawn(async {
                    let home = tempest_core::config::home_dir();
                    hosts::ssh_config_hosts(&home.join(".ssh/config"), &home)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(state) = &mut this.dialog
                    && let Dialog::AddHost { aliases: shown, .. } = &mut state.dialog
                {
                    *shown = aliases;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Add the machine the dialog names. `install` copies herdr-core
    /// there first, which the user has then just agreed to.
    pub(super) fn submit_add_host(
        &mut self,
        target: String,
        install: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !hosts::is_valid_ssh_destination(&target) {
            return self
                .fail_dialog("Give the host as ssh would take it: a name, or user@host", cx);
        }
        let Some(host) = self.host.clone() else {
            return self.fail_dialog("herdr-core is not running", cx);
        };
        // A name no host has, nor any folder still kept for one that
        // herdr-core has since forgotten: its folders must not come to
        // mean another machine.
        let taken: Vec<String> = self
            .machines
            .iter()
            .map(|machine| machine.name.clone())
            .chain(self.host_folders.folders.iter().map(|folder| folder.machine.clone()))
            .collect();
        let name = hosts::free_machine_name(&hosts::machine_name_for(&target), &taken);
        // This installation's own session there, so that another Tempest
        // logging in to the same account neither sees nor ends its terminals.
        let had_id = self.host_folders.client_id.is_some();
        let session = self.host_folders.remote_session();
        if !had_id {
            self.save_host_folders(cx);
        }
        if let Some(state) = &mut self.dialog {
            state.busy = true;
            state.error = None;
        }
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let dialled = target.clone();
            let added = cx
                .background_executor()
                .spawn(async move {
                    if !install {
                        return host
                            .client()
                            .add_machine(&dialled, Some(&name), Some(&session))
                            .map(drop)
                            .map_err(|error| add_failure(&error, &dialled));
                    }
                    install_and_add(&dialled, &name, &session).map_err(|error| (error, false))
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match added {
                Ok(()) => {
                    this.refresh_machines(cx);
                    this.close_dialog(window, cx);
                }
                Err((error, can_install)) => {
                    if let Some(state) = &mut this.dialog
                        && let Dialog::AddHost { install, .. } = &mut state.dialog
                    {
                        *install = can_install;
                    }
                    this.fail_dialog(error, cx);
                }
            });
        })
        .detach();
    }

    /// Ask which folder on a host to work in, offering the home directory.
    pub(super) fn open_add_host_folder(
        &mut self,
        machine: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = cx.new(|cx| InputState::new(window, cx).placeholder("/home/me/project"));
        self.open_dialog(
            Dialog::AddHostFolder { machine: machine.to_owned(), path: path.clone() },
            window,
            cx,
        );
        let Some(host) = self.host.clone() else {
            return;
        };
        let machine = machine.to_owned();
        cx.spawn_in(window, async move |_, cx| {
            let home = cx
                .background_executor()
                .spawn(async move {
                    host.client().exec(Some(&machine), "printf %s \"$HOME\"", None, ASK_WITHIN)
                })
                .await;
            let Ok(home) = home else { return };
            if !home.succeeded() || !home.text().starts_with('/') {
                return;
            }
            let _ = path.update_in(cx, |path, window, cx| {
                // Only if nothing has been typed meanwhile.
                if path.value().is_empty() {
                    path.set_value(format!("{}/", home.text().trim_end_matches('/')), window, cx);
                }
            });
        })
        .detach();
    }

    /// Add the folder the dialog names, once the machine says it is there.
    pub(super) fn submit_add_host_folder(
        &mut self,
        machine: String,
        path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if hosts::host_path(&machine, &path).is_none() {
            return self.fail_dialog("Give the folder's full path on that machine, from /", cx);
        }
        let Some(host) = self.host.clone() else {
            return self.fail_dialog("herdr-core is not running", cx);
        };
        if let Some(state) = &mut self.dialog {
            state.busy = true;
            state.error = None;
        }
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let (asked, looked) = (machine.clone(), path.clone());
            let there = cx
                .background_executor()
                .spawn(async move {
                    let line = format!("test -d {}", tempest_core::agents::shell_quote(&looked));
                    host.client().exec(Some(&asked), &line, None, ASK_WITHIN)
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match there {
                Ok(ran) if ran.succeeded() => {
                    let Some(workspace) = this.host_folders.add(&machine, &path) else {
                        return this.fail_dialog("That folder cannot be added", cx);
                    };
                    this.save_host_folders(cx);
                    this.close_dialog(window, cx);
                    this.select_workspace(&workspace, window, cx);
                }
                Ok(_) => this.fail_dialog(format!("{machine} has no folder {path}"), cx),
                Err(error) => this.fail_dialog(error.to_string(), cx),
            });
        })
        .detach();
    }

    /// Take a folder on a host out of the sidebar, after asking if it has
    /// tabs: what they run is ended.
    pub(super) fn remove_host_folder(
        &mut self,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let running = self
            .trees
            .get(path)
            .map(|tree| {
                tree.all_panes()
                    .iter()
                    .flat_map(|pane| pane.tabs.iter())
                    .filter(|tab| tab.terminal_id.is_some())
                    .count()
            })
            .unwrap_or_else(|| {
                self.hosted.values().filter(|hosted| hosted.workspace == path).count()
            });
        let path = path.to_owned();
        if running == 0 {
            return self.forget_host_folder(&path, window, cx);
        }
        // Its terminals can be ended only while there is a line to the
        // host: taken out now, they would run on there with no tab.
        let machine = hosts::parse_host_path(&path).map(|(machine, _)| machine.to_owned());
        let reachable = self
            .machines
            .iter()
            .any(|known| Some(&known.name) == machine.as_ref() && known.is_connected());
        if !reachable && self.machines.iter().any(|known| Some(&known.name) == machine.as_ref()) {
            self.notice = Some(format!(
                "{} is out of reach, so the terminals of this folder cannot be closed. Remove it once the host is connected.",
                machine.unwrap_or_default()
            ));
            cx.notify();
            return;
        }
        let answer = window.prompt(
            gpui_kit::PromptLevel::Warning,
            "Remove this folder from the sidebar?",
            Some(&format!(
                "{running} of its terminals {} still open, and will be closed. The folder itself is not touched.",
                if running == 1 { "is" } else { "are" }
            )),
            &["Remove", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if answer.await == Ok(0) {
                let _ = this
                    .update_in(cx, |this, window, cx| this.forget_host_folder(&path, window, cx));
            }
        })
        .detach();
    }

    fn forget_host_folder(&mut self, path: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.host_folders.remove(path);
        self.save_host_folders(cx);
        self.trees.remove(path);
        self.focused_panes.remove(path);
        self.drop_closed_terminals();
        if let Some(session) = &mut self.session {
            session.forget_workspace(path);
        }
        if self.selected.as_deref() == Some(path) {
            self.selected = None;
            let next = self
                .workspaces
                .values()
                .flatten()
                .map(|workspace| workspace.path.clone())
                .next()
                .or_else(|| self.host_workspace_paths().into_iter().next());
            if let Some(next) = next {
                self.select_workspace(&next, window, cx);
            }
        }
        self.schedule_save(cx);
        cx.notify();
    }

    /// Dial a host now rather than at herdr-core's next try.
    pub(super) fn connect_host(&mut self, machine: &str, cx: &mut Context<Self>) {
        let Some(host) = self.host.clone() else {
            return;
        };
        let machine = machine.to_owned();
        cx.spawn(async move |this, cx| {
            let dialled = cx
                .background_executor()
                .spawn(async move { host.client().connect_machine(&machine) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Err(error) = dialled {
                    this.notice = Some(error.to_string());
                }
                this.refresh_machines(cx);
            });
        })
        .detach();
    }

    /// Forget a host, after asking. What runs there keeps running; its
    /// folders leave the sidebar.
    pub(super) fn remove_host(
        &mut self,
        machine: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(host) = self.host.clone() else {
            return;
        };
        let machine = machine.to_owned();
        let answer = window.prompt(
            gpui_kit::PromptLevel::Warning,
            &format!("Remove {machine} from the hosts?"),
            Some("Its folders leave the sidebar. What is running there keeps running, and is shown again if the host is added again."),
            &["Remove", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let asked = machine.clone();
            let removed = cx
                .background_executor()
                .spawn(async move { host.client().remove_machine(&asked) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if let Err(error) = removed
                    && error.kind() != Some("machine_unknown")
                {
                    this.notice = Some(error.to_string());
                    cx.notify();
                    return;
                }
                // Detach the views only: herdr-core no longer lists the
                // machine's terminals, so nothing there is ended.
                let paths: Vec<String> =
                    this.host_folders.of(&machine).map(HostFolder::workspace_path).collect();
                for path in &paths {
                    if let Some(tree) = this.trees.remove(path) {
                        for pane in tree.all_panes() {
                            for id in pane.tabs.iter().filter_map(|tab| tab.terminal_id.as_ref()) {
                                this.terminals.remove(id);
                                this.tab_terminals.remove(id);
                            }
                        }
                    }
                    this.focused_panes.remove(path);
                    if let Some(session) = &mut this.session {
                        session.forget_workspace(path);
                    }
                }
                this.host_folders.remove_machine(&machine);
                this.save_host_folders(cx);
                if this.selected.as_ref().is_some_and(|selected| paths.contains(selected)) {
                    this.selected = None;
                    let next = this.workspaces.values().flatten().map(|ws| ws.path.clone()).next();
                    if let Some(next) = next {
                        this.select_workspace(&next, window, cx);
                    }
                }
                this.schedule_save(cx);
                this.refresh_machines(cx);
            });
        })
        .detach();
    }
}

/// Settings, SSH Hosts: the machines, whether there is a line to each,
/// and adding, dialling and removing them.
pub(super) fn hosts_page(view: &WeakEntity<AppView>) -> SettingPage {
    let view = view.clone();
    SettingPage::new("SSH Hosts")
        .icon(Icon::new(IconName::Globe))
        .description(
            "Other machines to run terminals and agents on, reached with ssh. herdr-core keeps what runs there alive when the line drops or Tempest quits.",
        )
        .group(
            SettingGroup::new()
                .title("Hosts")
                .item(SettingItem::render(move |_, _, cx| hosts_field(&view, cx))),
        )
}

fn hosts_field(view: &WeakEntity<AppView>, cx: &App) -> AnyElement {
    let Some(app) = view.upgrade() else {
        return div().into_any_element();
    };
    let app = app.read(cx);
    let mut body = div().w_full().flex().flex_col().gap_2();
    if app.host.is_none() {
        return body
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(theme::overlay())
                    .child("Hosts need herdr-core (hc), which is not running on this machine."),
            )
            .into_any_element();
    }
    if app.machines.is_empty() {
        body = body.child(div().text_size(px(12.)).text_color(theme::overlay()).child("None yet."));
    }
    for machine in &app.machines {
        let name = machine.name.clone();
        let folders = app.host_folders.of(&name).count();
        let mut row = div()
            .flex()
            .items_center()
            .gap_2()
            .child(div().size(px(7.)).flex_none().rounded_full().bg(state_color(Some(machine))))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_size(px(12.))
                            .child(
                                div()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child(name.clone()),
                            )
                            .child(
                                div()
                                    .font_family("Menlo")
                                    .text_size(px(11.))
                                    .text_color(theme::overlay())
                                    .truncate()
                                    .child(machine.target.clone()),
                            ),
                    )
                    .child(div().text_size(px(11.)).text_color(theme::overlay()).child(format!(
                        "{} · hc {} · {folders} folder{}",
                        state_words(machine),
                        machine.version,
                        if folders == 1 { "" } else { "s" }
                    ))),
            );
        if machine.state == "needs_login" {
            // A password or a code is typed into ssh itself, in a terminal.
            let line = format!("hc machine login {name}");
            row = row.child(
                Button::new(SharedString::from(format!("host-login-{name}")))
                    .outline()
                    .xsmall()
                    .label("Copy Login Command")
                    .tooltip("Run it in a Tempest terminal: ssh asks there")
                    .on_click(move |_, _, cx| {
                        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(line.clone()));
                    }),
            );
        }
        if !machine.is_connected() {
            let (dial, dialled) = (view.clone(), name.clone());
            row = row.child(
                Button::new(SharedString::from(format!("host-connect-{name}")))
                    .outline()
                    .xsmall()
                    .label("Connect")
                    .on_click(move |_, _, cx| {
                        let _ = dial.update(cx, |this, cx| this.connect_host(&dialled, cx));
                    }),
            );
        }
        let (add, added) = (view.clone(), name.clone());
        let (remove, removed) = (view.clone(), name.clone());
        row = row
            .child(
                Button::new(SharedString::from(format!("host-folder-{name}")))
                    .outline()
                    .xsmall()
                    .label("Add Folder…")
                    .on_click(move |_, window, cx| {
                        let _ = add.update(cx, |this, cx| {
                            this.settings_open = false;
                            this.open_add_host_folder(&added, window, cx)
                        });
                    }),
            )
            .child(
                Button::new(SharedString::from(format!("host-remove-{name}")))
                    .ghost()
                    .xsmall()
                    .icon(IconName::X)
                    .tooltip("Remove")
                    .on_click(move |_, window, cx| {
                        let _ =
                            remove.update(cx, |this, cx| this.remove_host(&removed, window, cx));
                    }),
            );
        body = body.child(row);
    }
    let add = view.clone();
    body.child(div().mt_1().flex().child(
        Button::new("host-add").outline().xsmall().label("Add Host…").on_click(
            move |_, window, cx| {
                let _ = add.update(cx, |this, cx| {
                    this.settings_open = false;
                    this.open_add_host(window, cx)
                });
            },
        ),
    ))
    .into_any_element()
}

/// Add a machine through the `hc` command line, which can copy itself
/// there first: the API alone only reports that it is missing.
fn install_and_add(target: &str, name: &str, session: &str) -> Result<(), String> {
    let hc = PathResolver::default()
        .resolve("hc", None)
        .map_err(|_| "herdr-core (hc) was not found on this machine".to_owned())?;
    let command = [
        hc.to_string_lossy().into_owned(),
        "machine".to_owned(),
        "add".to_owned(),
        "--install".to_owned(),
        "--json".to_owned(),
        "--name".to_owned(),
        name.to_owned(),
        "--session".to_owned(),
        session.to_owned(),
        "--".to_owned(),
        target.to_owned(),
    ];
    let mut env: BTreeMap<String, String> = std::env::vars().collect();
    env.insert("HC_SESSION".to_owned(), tempest_hc::session_name());
    let ran = tempest_core::process::run_with_timeout(
        &command,
        Some(&env),
        None,
        None,
        Duration::from_secs(300),
    )
    .ok_or_else(|| "hc could not be started".to_owned())?;
    if ran.exit_code == Some(0) {
        return Ok(());
    }
    if ran.timed_out {
        return Err(format!("Copying herdr-core to {target} took too long"));
    }
    // Its JSON error if it gave one; else what it printed.
    let said = if ran.stderr.trim().is_empty() { ran.stdout } else { ran.stderr };
    let message = serde_json::from_str::<serde_json::Value>(said.trim())
        .ok()
        .and_then(|value| {
            value["error"]["message"].as_str().or(value["message"].as_str()).map(str::to_owned)
        })
        .unwrap_or_else(|| said.trim().to_owned());
    Err(if message.is_empty() { format!("hc could not add {target}") } else { message })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_core_can_be_installed_and_other_failures_cannot() {
        let refused = |kind: &str| tempest_hc::HcError::Refused {
            kind: kind.into(),
            message: "ssh: connect to host vps port 22: Connection refused".into(),
        };
        assert!(add_failure(&refused("hc_missing"), "vps").1);
        assert!(add_failure(&refused("incompatible"), "vps").1);
        let (said, install) = add_failure(&refused("unreachable"), "vps");
        assert!(!install);
        assert!(said.contains("Connection refused"), "{said}");
        assert!(!add_failure(&refused("already_added"), "vps").1);
    }

    #[gpui_kit::test]
    async fn a_folder_on_a_host_is_a_workspace_without_what_needs_its_files(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::super::test_support::app_on_repo;
        let (scratch, view, cx) = app_on_repo(cx);
        let path = view.update_in(cx, |app, window, cx| {
            let path = app.host_folders.add("box", "/srv/app").unwrap();
            app.select_workspace(&path, window, cx);
            path
        });
        assert_eq!(path, "ssh://box/srv/app");
        view.update_in(cx, |app, window, cx| {
            assert_eq!(app.selected_host(), Some(("box".to_owned(), "/srv/app".to_owned())));
            // It has a pane with a tab, as any workspace has.
            let tab = app.current_pane().and_then(|pane| pane.selected_tab().cloned()).unwrap();
            assert_eq!(tab.kind, PaneTabKind::Shell);
            // The bar above it says where it is; there is no local toolbar.
            assert!(app.render_workspace_toolbar(cx).is_none());
            assert!(app.render_host_toolbar(cx).is_some());
            assert_eq!(app.render_hosts(cx).len(), 3, "a heading, the host, the folder");

            // What needs the files here is refused, and says so.
            app.run_command("vcs-view", window, cx);
            assert!(app.notice.as_deref().is_some_and(|notice| notice.contains("another machine")));
            app.notice = None;
            app.run_command("palette.files", window, cx);
            assert!(app.notice.is_some());
            assert!(app.palette.is_none());

            // Without herdr-core there is nothing to run it: said, not
            // started here by mistake.
            assert!(app.terminal_for(&tab, &path, cx).is_none());
            assert!(app.tab_errors[&tab.id].contains("herdr-core"));

            // A second tab opens in it.
            app.run_command("new-shell", window, cx);
            assert_eq!(app.current_pane().unwrap().tabs.len(), 2);
        });

        // Opened again, as at the next launch, while nothing is listed
        // for the host (it may only be out of reach): each tab keeps its
        // terminal's id, so that it finds its program rather than
        // starting another.
        view.update_in(cx, |app, window, cx| {
            let ids = |app: &AppView| -> Vec<String> {
                app.current_pane()
                    .unwrap()
                    .tabs
                    .iter()
                    .filter_map(|tab| tab.terminal_id.clone())
                    .collect()
            };
            let before = ids(app);
            assert_eq!(before.len(), 2);
            app.trees.remove(&path);
            app.select_workspace(&path, window, cx);
            assert_eq!(ids(app), before);
            // The files sidebar and the search do not follow it there.
            app.sidebar_mode = super::super::SidebarMode::Files;
            app.select_workspace(&scratch.workspace, window, cx);
            app.select_workspace(&path, window, cx);
            assert!(app.sidebar_mode == super::super::SidebarMode::Workspaces);
            assert!(!app.file_trees.contains_key(&path));
        });

        // Taken out of the sidebar (its tabs were never started, so the
        // question about them is answered in the test).
        view.update_in(cx, |app, window, cx| app.remove_host_folder(&path, window, cx));
        if cx.has_pending_prompt() {
            cx.simulate_prompt_answer("Remove");
        }
        cx.run_until_parked();
        view.update_in(cx, |app, _, _| {
            assert!(app.host_folders.folders.is_empty());
            assert!(!app.trees.contains_key(&path));
            assert_eq!(app.selected.as_deref(), Some(scratch.workspace.as_str()));
        });
        // What was kept is what a later launch reads.
        let kept = tempest_core::hosts::HostFolders::load(&tempest_core::config::Paths::new(
            &scratch.config,
        ));
        assert!(kept.folders.is_empty());
    }

    #[test]
    fn a_terminal_on_a_host_belongs_to_a_folder_there_and_names_no_files_here() {
        use tempest_term::hosted::{LABEL_KIND, LABEL_TERMINAL, LABEL_WORKSPACE};
        let terminal = |address: &str, workspace: &str| -> tempest_hc::HcTerminal {
            serde_json::from_value(serde_json::json!({
                "address": address,
                "state": "live",
                "labels": {
                    LABEL_TERMINAL: "id-1",
                    LABEL_WORKSPACE: workspace,
                    LABEL_KIND: "pi",
                    "tempest.transcript": "/etc/passwd",
                },
            }))
            .unwrap()
        };
        let read = |address: &str, workspace: &str| {
            let app_terminals = vec![terminal(address, workspace)];
            super::super::agents::hosted_of(&app_terminals)
        };
        // Here, its labels are its own.
        let here = read("t7", "/Users/me/app");
        assert_eq!(here["id-1"].session.as_deref(), Some("/etc/passwd"));
        // There, it is taken for a folder on its own machine only, and
        // what it says of a transcript is not a file to read here.
        let there = read("box/t7", "ssh://box/srv/app");
        assert_eq!(there["id-1"].workspace, "ssh://box/srv/app");
        assert_eq!(there["id-1"].session, None);
        assert!(read("box/t7", "/Users/me/app").is_empty());
        assert!(read("box/t7", "ssh://other/srv/app").is_empty());
    }

    #[test]
    fn a_machines_line_is_said_in_a_few_words() {
        let machine = |state: &str, why: Option<&str>| Machine {
            name: "vps".into(),
            state: state.into(),
            why: why.map(str::to_owned),
            ..Default::default()
        };
        assert_eq!(state_words(&machine("connected", None)), "Connected");
        assert_eq!(state_words(&machine("unreachable", Some("no route"))), "no route");
        assert_eq!(state_words(&machine("unreachable", None)), "Out of reach");
    }
}
