//! The frame around the work: the title bar with the worktree's toolbar,
//! the activity bar down the left, the sidebar's foot and the status bar.

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::menu::{DropdownMenu, PopupMenu, PopupMenuItem};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Icon, Sizable, TitleBar};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, Hsla, SharedString, Window, div, px};
use tempest_core::attention::Activity;
use tempest_core::pane::default_worktree_tab;
use tempest_core::types::PaneTabKind;

use super::{AppView, SidebarMode};
use crate::theme;

/// The width of the activity bar.
const ACTIVITY_BAR_WIDTH: f32 = 44.;

/// The icon that stands for a kind of tab.
pub(super) fn tab_icon(kind: PaneTabKind) -> IconName {
    match kind {
        PaneTabKind::Shell => IconName::SquareTerminal,
        PaneTabKind::Claude | PaneTabKind::Pi | PaneTabKind::Codex | PaneTabKind::Antigravity => {
            IconName::Bot
        }
        PaneTabKind::Browser => IconName::Globe,
        PaneTabKind::HistoryViewer => IconName::MessagesSquare,
        PaneTabKind::MarkdownViewer => IconName::BookOpen,
        PaneTabKind::Editor => IconName::FileCode,
        PaneTabKind::ImageViewer => IconName::Image,
        PaneTabKind::PrDashboard => IconName::GitPullRequest,
        PaneTabKind::KeymapHelp => IconName::Keyboard,
    }
}

/// What can be opened in a new tab or a new pane from the toolbar: the
/// label, the kind, and whether it continues the last session.
const NEW_ITEMS: [(&str, PaneTabKind, bool); 11] = [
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

impl AppView {
    /// The plus at the end of a pane's tabs: a menu of what can be opened
    /// in that pane, as tempest2 has it (the same list as the toolbar's New).
    pub(super) fn render_new_tab_button(
        &self,
        pane_id: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let view = cx.entity().downgrade();
        let pane_id = pane_id.to_owned();
        div()
            .mx_1()
            .flex_none()
            .child(
                Button::new(SharedString::from(format!("add-{pane_id}")))
                    .ghost()
                    .xsmall()
                    .icon(IconName::Plus)
                    .tooltip("New Tab")
                    .dropdown_menu(move |mut menu: PopupMenu, _, _| {
                        for (index, (label, kind, resume)) in NEW_ITEMS.into_iter().enumerate() {
                            // The viewers come after the things that run.
                            if index == 9 {
                                menu = menu.separator();
                            }
                            let (view, pane_id) = (view.clone(), pane_id.clone());
                            menu = menu.item(
                                PopupMenuItem::new(label).icon(Icon::new(tab_icon(kind))).on_click(
                                    move |_, window, cx| {
                                        let (view, pane_id) = (view.clone(), pane_id.clone());
                                        // After the menu has closed and given focus back.
                                        window.defer(cx, move |window, cx| {
                                            let _ = view.update(cx, |this, cx| {
                                                this.open_tab_in_pane(
                                                    &pane_id, kind, resume, window, cx,
                                                )
                                            });
                                        });
                                    },
                                ),
                            );
                        }
                        menu
                    }),
            )
            .into_any_element()
    }

    /// Open a tab of a kind in one pane, which comes to the front.
    pub(super) fn open_tab_in_pane(
        &mut self,
        pane_id: &str,
        kind: PaneTabKind,
        resume: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(path) = self.selected.clone() {
            self.focused_panes.insert(path, pane_id.to_owned());
        }
        self.open_tab_of_kind(kind, resume, false, window, cx);
    }

    /// Open a tab of a kind, in the pane in front or in a new pane beside it.
    pub(super) fn open_tab_of_kind(
        &mut self,
        kind: PaneTabKind,
        resume: bool,
        split: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut tab = default_worktree_tab(Some(kind));
        tab.resume = resume;
        if split {
            return self.split_pane_with(tab, window, cx);
        }
        if let Some(pane_id) = self.current_pane(cx).map(|pane| pane.id.clone()) {
            self.add_tab(&pane_id, tab, window, cx);
        }
    }

    /// The title bar: the window's buttons, the sidebar's switch and the
    /// app's name. It is also what the window is dragged by.
    pub(super) fn render_title_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let repo_name = {
            let core = self.core.read(cx);
            self.selected.as_ref().and_then(|path| {
                let worktree =
                    core.worktrees.values().flatten().find(|worktree| &worktree.path == path)?;
                core.repos
                    .iter()
                    .find(|repo| repo.path == worktree.repo_path)
                    .map(|r| r.name.clone())
            })
        };
        let left = div().flex().items_center().gap_2().child(
            Button::new("title-sidebar")
                .ghost()
                .small()
                .icon(if self.sidebar_visible {
                    IconName::PanelLeftClose
                } else {
                    IconName::PanelLeftOpen
                })
                .tooltip(if self.sidebar_visible { "Hide Sidebar" } else { "Show Sidebar" })
                .on_click(cx.listener(|this, _, window, cx| {
                    this.run_command("toggle-sidebar", window, cx)
                })),
        );
        let title = div()
            .flex_1()
            .flex()
            .justify_center()
            .text_size(px(12.))
            .text_color(theme::overlay())
            .child(match repo_name {
                Some(name) => format!("{name} — Tempest"),
                None => "Tempest".to_owned(),
            });
        // As wide as the left side and the window's buttons, so that the
        // title sits in the middle of the window.
        let right = div().w(px(112.)).flex_none();
        TitleBar::new().child(left).child(title).child(right).into_any_element()
    }

    /// The worktree's toolbar, above its panes: its name and how its
    /// agents are doing; then what can be opened or run in it.
    pub(super) fn render_worktree_toolbar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let path = self.selected.clone()?;
        let (worktree_label, worktree_path, repo, apps, scripts, activity) = {
            let core = self.core.read(cx);
            let worktree =
                core.worktrees.values().flatten().find(|worktree| worktree.path == path)?;
            let repo = core.repos.iter().find(|repo| repo.path == worktree.repo_path).cloned();
            let apps = core.installed_apps.clone();
            let scripts = core.scripts.get(&path).cloned().unwrap_or_default();
            let activity = core.worktree_activity(&worktree.path).unwrap_or(Activity::Idle);
            (worktree.label().to_owned(), worktree.path.clone(), repo, apps, scripts, activity)
        };
        let _ = worktree_path;
        let view = cx.entity().downgrade();

        let mut left = div().flex().items_center().gap_2().min_w_0().child(
            div()
                .text_size(px(12.))
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .truncate()
                .child(worktree_label),
        );
        left = left.child(status_badge(activity));
        if let Some((run_id, run_name)) =
            self.core.read(cx).fan_out_run_for_worktree(&worktree_path)
        {
            left = left.child(
                Button::new("toolbar-compare-run")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Columns2)
                    .label(format!("Compare: {run_name}"))
                    .tooltip("Open Compare Agent Runs view for this run")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_fan_out_view(Some(run_id.clone()), window, cx)
                    })),
            );
        }
        if let Some(moved) = self.core.read(cx).moved_worktrees.get(&worktree_path).cloned() {
            let jump_path = worktree_path.clone();
            let tip = format!("Open moved worktree on {} ({})", moved.machine, moved.host_path);
            left = left.child(
                Button::new("toolbar-moved-to-host")
                    .debug_selector(|| "toolbar-moved-to-host".to_owned())
                    .ghost()
                    .xsmall()
                    .icon(IconName::Server)
                    .label(format!("Moved to {}", moved.machine))
                    .tooltip(tip)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.jump_to_moved_host_worktree(&jump_path, window, cx);
                    })),
            );
            let stop_term_id =
                self.core.read(cx).stop_local_agent_button_target(&worktree_path, &moved);
            if let Some(stop_term_id) = stop_term_id {
                left = left.child(
                    Button::new("toolbar-stop-moved-local-agent")
                        .debug_selector(|| "toolbar-stop-moved-local-agent".to_owned())
                        .outline()
                        .xsmall()
                        .label("Stop Local Agent")
                        .tooltip("Stop the local agent now that the host agent is running")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.confirm_stop_moved_local_agent(&stop_term_id, cx);
                        })),
                );
            }
        }
        if let Some((fallback_key, fallback_move_id, fallback_tip)) =
            self.core.read(cx).failed_exact_resume_fallback_for(&worktree_path)
        {
            left = left.child(
                Button::new("toolbar-continue-move-handoff")
                    .debug_selector(|| "toolbar-continue-move-handoff".to_owned())
                    .outline()
                    .xsmall()
                    .label("Continue with Hand-off Prompt")
                    .tooltip(fallback_tip)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.continue_failed_exact_resume_with_handoff(
                            &fallback_key,
                            &fallback_move_id,
                            window,
                            cx,
                        );
                    })),
            );
        }

        // New and Split offer the same things, in a tab or in a pane.
        let menu_of = |split: bool| {
            let view = view.clone();
            move |mut menu: PopupMenu, _: &mut Window, _: &mut Context<PopupMenu>| {
                for (index, (label, kind, resume)) in NEW_ITEMS.into_iter().enumerate() {
                    // The viewers come after the things that run.
                    if index == 9 {
                        menu = menu.separator();
                    }
                    let view = view.clone();
                    menu = menu.item(
                        PopupMenuItem::new(label).icon(Icon::new(tab_icon(kind))).on_click(
                            move |_, window, cx| {
                                let view = view.clone();
                                // After the menu has closed and given focus back.
                                window.defer(cx, move |window, cx| {
                                    let _ = view.update(cx, |this, cx| {
                                        this.open_tab_of_kind(kind, resume, split, window, cx)
                                    });
                                });
                            },
                        ),
                    );
                }
                if !split {
                    let view = view.clone();
                    menu = menu.separator().item(
                        PopupMenuItem::new("Run with Several Agents…")
                            .icon(Icon::new(IconName::Columns2))
                            .on_click(move |_, window, cx| {
                                let view = view.clone();
                                window.defer(cx, move |window, cx| {
                                    let _ = view.update(cx, |this, cx| {
                                        this.open_fan_out_dialog(None, window, cx)
                                    });
                                });
                            }),
                    );
                }
                menu
            }
        };
        let tool = |id: &'static str, icon: IconName, label: &'static str| {
            Button::new(id).ghost().xsmall().icon(icon).label(label).dropdown_caret(true)
        };

        let (open_in_view, open_in_path) = (view.clone(), path.clone());
        let (scripts_view, scripts_path) = (view.clone(), path.clone());
        let refresh_view = view.clone();

        let right = div()
            .flex()
            .items_center()
            .gap_1()
            .child(tool("toolbar-new", IconName::Plus, "New").dropdown_menu(menu_of(false)))
            .child(tool("toolbar-split", IconName::Columns2, "Split").dropdown_menu(menu_of(true)))
            .when(!apps.is_empty(), |right| {
                right.child(
                    tool("toolbar-open-in", IconName::ExternalLink, "Open In").dropdown_menu(
                        move |mut menu, _, _| {
                            for app in &apps {
                                let (view, path, id) =
                                    (open_in_view.clone(), open_in_path.clone(), app.id);
                                menu = menu.item(PopupMenuItem::new(app.name).on_click(
                                    move |_, window, cx| {
                                        let (view, path) = (view.clone(), path.clone());
                                        window.defer(cx, move |window, cx| {
                                            let _ = view.update(cx, |this, cx| {
                                                this.open_worktree_in(id, &path, window, cx)
                                            });
                                        });
                                    },
                                ));
                            }
                            menu
                        },
                    ),
                )
            })
            .child(
                // The worktree's scripts, by where they are declared.
                Button::new("toolbar-scripts")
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
                                    let (view, path, script) =
                                        (view.clone(), path.clone(), script.clone());
                                    window.defer(cx, move |window, cx| {
                                        let _ = view.update(cx, |this, cx| {
                                            this.run_script(path, script, window, cx)
                                        });
                                    });
                                },
                            ));
                        }
                        if !scripts.is_empty() {
                            menu = menu.separator();
                        }
                        let (view, repo) = (scripts_view.clone(), repo.clone());
                        menu.item(PopupMenuItem::new("Manage Scripts…").on_click(
                            move |_, window, cx| {
                                let (view, repo) = (view.clone(), repo.clone());
                                window.defer(cx, move |window, cx| {
                                    let _ = view.update(cx, |this, cx| {
                                        if let Some(repo) = repo {
                                            this.open_manage_scripts(repo, window, cx);
                                        }
                                    });
                                });
                            },
                        ))
                    })
                    // Build files change: look again whenever the menu opens.
                    .on_open_change(move |open, _, cx| {
                        if *open {
                            let _ = refresh_view.update(cx, |this, cx| this.refresh_scripts(cx));
                        }
                    }),
            )
            .child(
                Button::new("toolbar-session-panel")
                    .ghost()
                    .xsmall()
                    .icon(if self.session_panel_visible {
                        IconName::PanelRightClose
                    } else {
                        IconName::PanelRightOpen
                    })
                    .tooltip(if self.session_panel_visible {
                        "Hide Session Panel"
                    } else {
                        "Show Session Panel"
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.run_command("session-panel.toggle", window, cx)
                    })),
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

    /// The strip of icons down the left edge that chooses what the
    /// sidebar and the main area show.
    pub(super) fn render_activity_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        // PR Review, the managers and Scheduled Work cover the sidebar,
        // the Git view and the Run pane: while one shows, theirs are not lit.
        let review = self.pr_review_open;
        let managing = self.worktree_manager_view().is_some();
        let sessions = self.session_manager_view().is_some();
        let comparing = self.fan_out_view.is_some();
        let scheduling = self.scheduled_work.is_some();
        let covered = review || self.managing.is_some() || comparing || scheduling;
        let showing =
            |mode: SidebarMode| !covered && self.sidebar_visible && self.sidebar_mode == mode;
        let has_worktree = self.selected.is_some();
        let vcs =
            !covered && self.selected.as_ref().is_some_and(|path| self.vcs_mode.contains(path));
        let core = self.core.read(cx);
        let run =
            !covered && self.selected.as_ref().is_some_and(|path| core.run_pane_visible(path));
        // Who is waiting: the badge is red when someone needs an answer.
        let waiting: Vec<Activity> = core
            .attention
            .active()
            .into_iter()
            .map(|agent| agent.state)
            .filter(|state| matches!(state, Activity::NeedsInput | Activity::DoneUnseen))
            .collect();
        let badge = (!waiting.is_empty()).then(|| {
            let urgent = waiting.contains(&Activity::NeedsInput);
            div()
                .absolute()
                .top(px(-2.))
                .right(px(-2.))
                .min_w(px(14.))
                .h(px(14.))
                .px_1()
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(9.))
                .font_weight(gpui_kit::FontWeight::BOLD)
                .text_color(theme::crust())
                .bg(if urgent { theme::red() } else { theme::blue() })
                .child(if waiting.len() > 99 {
                    "99+".to_owned()
                } else {
                    waiting.len().to_string()
                })
        });
        let divider = || div().w(px(20.)).h(px(1.)).my_1().bg(theme::surface0());

        div()
            .w(px(ACTIVITY_BAR_WIDTH))
            .h_full()
            .flex_none()
            .py_2()
            .flex()
            .flex_col()
            .items_center()
            .gap_1()
            .bg(theme::crust())
            .border_r_1()
            .border_color(theme::surface0())
            .child(activity_button(
                IconName::Layers,
                "Worktrees  ⌘1",
                "sidebar.workspaces",
                showing(SidebarMode::Worktrees),
                true,
                theme::blue(),
                cx,
            ))
            .child(activity_button(
                IconName::FolderTree,
                "Files  ⌘2",
                "sidebar.files",
                showing(SidebarMode::Files),
                has_worktree,
                theme::blue(),
                cx,
            ))
            .child(activity_button(
                IconName::GitBranch,
                "Version Control  ⌘5",
                "vcs-view",
                vcs,
                has_worktree,
                theme::blue(),
                cx,
            ))
            .child(
                activity_button(
                    IconName::Bell,
                    "Attention",
                    "sidebar.attention",
                    showing(SidebarMode::Attention),
                    true,
                    theme::blue(),
                    cx,
                )
                .children(badge),
            )
            .child(divider())
            .child(activity_button(
                IconName::GitPullRequest,
                "PR Review  ⌘4",
                "dashboard-view",
                review,
                true,
                theme::blue(),
                cx,
            ))
            .child(activity_button(
                IconName::HardDrive,
                "Worktree Manager",
                "worktree-manager",
                managing,
                // Lit with nothing left to manage, it still closes.
                managing || !self.core.read(cx).repos.is_empty(),
                theme::blue(),
                cx,
            ))
            .child(activity_button(
                IconName::Columns2,
                "Agent Runs",
                "fan-out.compare",
                comparing,
                comparing || !self.core.read(cx).repos.is_empty(),
                theme::blue(),
                cx,
            ))
            .child(activity_button(
                IconName::Cpu,
                "Session Manager",
                "session-manager",
                sessions,
                true,
                theme::blue(),
                cx,
            ))
            .child(activity_button(
                IconName::Clock,
                "Scheduled Work",
                "scheduled-work",
                scheduling,
                true,
                theme::blue(),
                cx,
            ))
            .child(div().flex_1())
            .child(divider())
            .child(activity_button(
                IconName::Terminal,
                "Run Pane",
                "run-pane.toggle",
                run,
                has_worktree,
                theme::green(),
                cx,
            ))
            .child(activity_button(
                IconName::Settings,
                "Settings  ⌘,",
                "open-settings",
                false,
                true,
                theme::blue(),
                cx,
            ))
            .into_any_element()
    }

    /// The foot of the worktree list: adding a repository.
    pub(super) fn render_sidebar_foot(&self, cx: &mut Context<Self>) -> AnyElement {
        let view = cx.entity().downgrade();
        div()
            .flex_none()
            .px_2()
            .py_1()
            .flex()
            .items_center()
            .border_t_1()
            .border_r_1()
            .border_color(theme::surface0())
            .child(
                Button::new("sidebar-add-repo")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Plus)
                    .label("Add repository")
                    .on_click(
                        cx.listener(|this, _, window, cx| this.run_command("add-repo", window, cx)),
                    ),
            )
            .child(div().flex_1())
            .child(
                Button::new("sidebar-more")
                    .ghost()
                    .small()
                    .icon(IconName::Ellipsis)
                    .tooltip("More")
                    .dropdown_menu(move |menu, _, _| {
                        let view = view.clone();
                        let mut menu = menu;
                        for (label, command) in [
                            ("Add Remote Repository…", "clone-repo"),
                            ("Add SSH Host…", "add-host"),
                        ] {
                            let view = view.clone();
                            menu = menu.item(PopupMenuItem::new(label).on_click(
                                move |_, window, cx| {
                                    let view = view.clone();
                                    window.defer(cx, move |window, cx| {
                                        let _ = view.update(cx, |this, cx| {
                                            this.run_command(command, window, cx)
                                        });
                                    });
                                },
                            ));
                        }
                        menu
                    }),
            )
            .into_any_element()
    }
}

/// How a worktree's agents are doing, as a word in a pill.
fn status_badge(activity: Activity) -> gpui_kit::Div {
    let (label, colour) = match activity {
        Activity::NeedsInput => ("Needs input", theme::red()),
        Activity::DoneUnseen => ("Finished", theme::blue()),
        Activity::Working => ("Working", theme::green()),
        Activity::Idle => ("Idle", theme::overlay()),
    };
    div()
        .flex()
        .items_center()
        .gap_1p5()
        .px_2()
        .py_0p5()
        .rounded_full()
        .bg(colour.opacity(0.15))
        .text_size(px(10.))
        .text_color(colour)
        .child(div().size(px(6.)).rounded_full().bg(colour))
        .child(label)
}

/// One icon of the activity bar. An active one is lit, with a bar of the
/// accent colour at its edge.
fn activity_button(
    icon: IconName,
    tooltip: &'static str,
    command: &'static str,
    active: bool,
    enabled: bool,
    accent: Hsla,
    cx: &mut Context<AppView>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let lit = if accent == theme::green() { theme::green() } else { theme::text() };
    div()
        .id(SharedString::from(format!("activity-{command}")))
        .relative()
        .size(px(32.))
        .flex()
        .items_center()
        .justify_center()
        .rounded_md()
        .text_color(match (enabled, active) {
            (false, _) => theme::surface1(),
            (true, true) => lit,
            (true, false) => theme::overlay(),
        })
        .when(active && enabled, |button| button.bg(theme::surface0()))
        .when(enabled, |button| {
            button
                .cursor_pointer()
                .hover(|style| style.bg(theme::surface0()).text_color(lit))
                .on_click(
                    cx.listener(move |this, _, window, cx| this.run_command(command, window, cx)),
                )
        })
        .tooltip(move |window, cx| Tooltip::new(tooltip).build(window, cx))
        .when(active && enabled, |button| {
            button.child(
                div()
                    .absolute()
                    .left(px(-6.))
                    .top_1()
                    .bottom_1()
                    .w(px(2.))
                    .rounded_r_sm()
                    .bg(accent),
            )
        })
        .child(Icon::new(icon).with_size(px(17.)))
}
