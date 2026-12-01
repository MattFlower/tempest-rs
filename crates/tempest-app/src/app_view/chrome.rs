//! The frame around the work: the title bar with the workspace's toolbar,
//! the activity bar down the left, the sidebar's foot and the status bar.

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Icon, Sizable, TitleBar};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, Hsla, SharedString, Window, div, px};
use tempest_core::attention::Activity;
use tempest_core::pane::default_workspace_tab;
use tempest_core::types::PaneTabKind;
use tempest_core::usage;

use super::{AppView, SidebarMode};
use crate::theme;

/// The width of the activity bar.
const ACTIVITY_BAR_WIDTH: f32 = 44.;
/// The height of the status bar.
const STATUS_BAR_HEIGHT: f32 = 26.;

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
    /// Open a tab of a kind, in the pane in front or in a new pane beside it.
    pub(super) fn open_tab_of_kind(
        &mut self,
        kind: PaneTabKind,
        resume: bool,
        split: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut tab = default_workspace_tab(Some(kind));
        tab.resume = resume;
        if split {
            return self.split_pane_with(tab, window, cx);
        }
        if let Some(pane_id) = self.current_pane().map(|pane| pane.id.clone()) {
            self.add_tab(&pane_id, tab, window, cx);
        }
    }

    /// The title bar. Beside the window's buttons: the sidebar's switch,
    /// the workspace in front and how it is doing; at the far end, what
    /// can be opened or run in it.
    pub(super) fn render_title_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let view = cx.entity().downgrade();
        let workspace = self.selected.as_ref().and_then(|path| {
            self.workspaces.values().flatten().find(|workspace| &workspace.path == path)
        });
        let repo = workspace
            .and_then(|workspace| self.repos.iter().find(|repo| repo.path == workspace.repo_path));

        let mut left = div().flex().items_center().gap_2().min_w_0().child(
            Button::new("toolbar-sidebar")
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
        match workspace {
            Some(workspace) => {
                if let Some(repo) = repo {
                    left = left
                        .child(
                            div()
                                .text_size(px(13.))
                                .text_color(theme::subtext())
                                .child(repo.name.clone()),
                        )
                        .child(div().text_size(px(12.)).text_color(theme::overlay()).child("/"));
                }
                left = left.child(
                    div()
                        .text_size(px(13.))
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .truncate()
                        .child(workspace.name.clone()),
                );
                if let Some(activity) = self.workspace_activity(&workspace.path) {
                    left = left.child(status_badge(activity));
                }
            }
            None => {
                left = left
                    .child(div().text_size(px(13.)).text_color(theme::subtext()).child("Tempest"));
            }
        }

        let mut right = div().flex().items_center().gap_1().pr_2();
        if workspace.is_some() {
            let menu_of = |split: bool| {
                let view = view.clone();
                move |mut menu: gpui_kit::component::menu::PopupMenu,
                      _: &mut Window,
                      _: &mut Context<_>| {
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
                    menu
                }
            };
            let apps = self.installed_apps.clone();
            let open_in_view = view.clone();
            let workspace_path = self.selected.clone().unwrap_or_default();
            right = right
                .child(
                    Button::new("toolbar-new")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Plus)
                        .label("New")
                        .dropdown_caret(true)
                        .dropdown_menu(menu_of(false)),
                )
                .child(
                    Button::new("toolbar-split")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Columns2)
                        .label("Split")
                        .dropdown_caret(true)
                        .dropdown_menu(menu_of(true)),
                )
                .when(!apps.is_empty(), |right| {
                    right.child(
                        Button::new("toolbar-open-in")
                            .ghost()
                            .xsmall()
                            .icon(IconName::ExternalLink)
                            .label("Open In")
                            .dropdown_caret(true)
                            .dropdown_menu(move |mut menu, _, _| {
                                for app in &apps {
                                    let (view, path, id) =
                                        (open_in_view.clone(), workspace_path.clone(), app.id);
                                    menu = menu.item(PopupMenuItem::new(app.name).on_click(
                                        move |_, window, cx| {
                                            let (view, path) = (view.clone(), path.clone());
                                            window.defer(cx, move |window, cx| {
                                                let _ = view.update(cx, |this, cx| {
                                                    this.open_workspace_in(id, &path, window, cx)
                                                });
                                            });
                                        },
                                    ));
                                }
                                menu
                            }),
                    )
                })
                .child(div().w(px(1.)).h(px(16.)).mx_1().bg(theme::surface1()))
                .child(
                    Button::new("toolbar-run")
                        .ghost()
                        .small()
                        .icon(Icon::new(IconName::Play).text_color(theme::green()))
                        .tooltip("Run Script…")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.run_command("run-script", window, cx)
                        })),
                )
                .child(
                    Button::new("toolbar-session-panel")
                        .ghost()
                        .small()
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
        }
        TitleBar::new().child(left).child(right).into_any_element()
    }

    /// The strip of icons down the left edge that chooses what the
    /// sidebar and the main area show.
    pub(super) fn render_activity_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let showing = |mode: SidebarMode| self.sidebar_visible && self.sidebar_mode == mode;
        let has_workspace = self.selected.is_some();
        let vcs = self.selected.as_ref().is_some_and(|path| self.vcs_mode.contains(path));
        let run = self.selected.as_ref().is_some_and(|path| self.run_pane_visible(path));
        let review = self
            .current_pane()
            .and_then(|pane| pane.selected_tab())
            .is_some_and(|tab| tab.kind == PaneTabKind::PrDashboard);
        // Who is waiting: the badge is red when someone needs an answer.
        let waiting: Vec<Activity> = self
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
                "Workspaces  ⌘1",
                "sidebar.workspaces",
                showing(SidebarMode::Workspaces),
                true,
                theme::blue(),
                cx,
            ))
            .child(activity_button(
                IconName::FolderTree,
                "Files  ⌘2",
                "sidebar.files",
                showing(SidebarMode::Files),
                has_workspace,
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
                "Code Review  ⌘4",
                "pr-dashboard",
                review,
                has_workspace,
                theme::blue(),
                cx,
            ))
            .child(activity_button(
                IconName::GitBranch,
                "Version Control  ⌘5",
                "vcs-view",
                vcs,
                has_workspace,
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
                has_workspace,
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

    /// The foot of the workspace list: adding a repository.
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
                        menu.item(PopupMenuItem::new("Add Remote Repository…").on_click(
                            move |_, window, cx| {
                                let view = view.clone();
                                window.defer(cx, move |window, cx| {
                                    let _ = view.update(cx, |this, cx| {
                                        this.run_command("clone-repo", window, cx)
                                    });
                                });
                            },
                        ))
                    }),
            )
            .into_any_element()
    }

    /// The status bar along the bottom: where the workspace stands on the
    /// left, what today has cost on the right.
    pub(super) fn render_status_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut bar = div()
            .h(px(STATUS_BAR_HEIGHT))
            .w_full()
            .flex_none()
            .px_3()
            .flex()
            .items_center()
            .gap_3()
            .bg(theme::crust())
            .border_t_1()
            .border_color(theme::surface0())
            .text_size(px(11.))
            .text_color(theme::subtext());

        // The branch or bookmark, and what has changed on it.
        let info = self.selected.as_ref().and_then(|path| self.sidebar_info.get(path));
        if let Some(branch) = info.and_then(|info| info.bookmark_name.clone()) {
            bar = bar.child(
                div()
                    .id("status-branch")
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .hover(|style| style.bg(theme::surface0()).text_color(theme::text()))
                    .tooltip(|window, cx| Tooltip::new("Version Control").build(window, cx))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.run_command("vcs-view", window, cx)),
                    )
                    .child(Icon::new(IconName::GitBranch).xsmall())
                    .child(branch),
            );
        }
        if let Some(stats) =
            info.and_then(|info| info.diff_stats).filter(|stats| stats.files_changed > 0)
        {
            bar = bar.child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(div().text_color(theme::green()).child(format!("+{}", stats.additions)))
                    .child(div().text_color(theme::red()).child(format!("−{}", stats.deletions))),
            );
        }
        bar = bar.child(div().flex_1());

        if let Some(shown) = &self.usage
            && let Some(today) = shown.data.daily_totals
        {
            let stale = shown.is_stale;
            let pill = |label: &'static str, tokens: &usage::UsageTokens| {
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .px_2()
                    .py_0p5()
                    .rounded_full()
                    .bg(theme::surface0())
                    .when(stale, |pill| pill.opacity(0.6))
                    .child(
                        div()
                            .text_size(px(9.))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme::overlay())
                            .child(label),
                    )
                    .child(
                        div()
                            .text_color(theme::text())
                            .child(usage::format_cost(tokens.total_cost)),
                    )
                    .child(
                        div()
                            .text_color(theme::overlay())
                            .child(usage::format_tokens(tokens.total_tokens)),
                    )
            };
            // The agents behind today's figure, dearest first.
            let agents = usage::sort_agent_breakdowns(&shown.data.agent_breakdowns);
            if agents.len() > 1 {
                let shares = agents
                    .iter()
                    .map(|(name, tokens)| {
                        format!("{name} {}", usage::format_cost(tokens.total_cost))
                    })
                    .collect::<Vec<_>>()
                    .join("  ·  ");
                bar = bar.child(div().truncate().text_color(theme::overlay()).child(shares));
            }
            bar = bar.child(pill("TODAY", &today));
            let project = self
                .selected
                .as_ref()
                .and_then(|path| shown.data.project_breakdowns.get(&usage::project_slug(path)));
            if let Some(project) = project {
                bar = bar.child(pill("PROJECT", project));
            }
        }
        bar.into_any_element()
    }
}

/// How a workspace's agents are doing, as a word in a pill.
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
