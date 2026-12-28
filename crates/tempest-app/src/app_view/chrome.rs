//! The frame around the work: the title bar with the worktree's toolbar,
//! the activity bar down the left, the sidebar's foot and the status bar.

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::menu::{DropdownMenu, PopupMenu, PopupMenuItem};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Icon, Sizable, TitleBar};
use gpui_kit::prelude::*;
use gpui_kit::{
    Anchor, AnyElement, App, Context, Hsla, MouseButton, SharedString, Window, div, px,
};
use tempest_core::attention::Activity;
use tempest_core::config::{IssueTracker, RepoSettings, ResolvedNotificationsConfig};
use tempest_core::pane::{default_omlx_tab, default_worktree_tab};
use tempest_core::types::PaneTabKind;

use super::{AppView, SidebarMode};
use crate::theme;

/// The width of the activity bar.
const ACTIVITY_BAR_WIDTH: f32 = 44.;

/// Automatic ticket pickup in all repositories together.
#[derive(Clone, Debug, PartialEq, Eq)]
enum AutoPickupOverview {
    /// Switched off for every repository.
    Disabled,
    /// No repository has it on.
    Unused,
    /// Paused in Settings for every tracker that tickets are taken from.
    Paused,
    /// On, but the last check of a repository failed.
    Failing {
        tracker: IssueTracker,
        repo: String,
        error: String,
    },
    On,
}

/// The icon that stands for a kind of tab.
pub(super) fn tab_icon(kind: PaneTabKind) -> IconName {
    match kind {
        PaneTabKind::Shell => IconName::SquareTerminal,
        PaneTabKind::Claude
        | PaneTabKind::Pi
        | PaneTabKind::Codex
        | PaneTabKind::Antigravity
        | PaneTabKind::Vibe => IconName::Bot,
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
const NEW_ITEMS: [(&str, PaneTabKind, bool); 13] = [
    ("Terminal", PaneTabKind::Shell, false),
    ("Claude", PaneTabKind::Claude, false),
    ("Claude (Continue)", PaneTabKind::Claude, true),
    ("Pi", PaneTabKind::Pi, false),
    ("Pi (Continue)", PaneTabKind::Pi, true),
    ("Codex", PaneTabKind::Codex, false),
    ("Codex (Continue)", PaneTabKind::Codex, true),
    ("Antigravity", PaneTabKind::Antigravity, false),
    ("Antigravity (Continue)", PaneTabKind::Antigravity, true),
    ("Mistral Vibe", PaneTabKind::Vibe, false),
    ("Mistral Vibe (Continue)", PaneTabKind::Vibe, true),
    ("Browser", PaneTabKind::Browser, false),
    ("Chat History", PaneTabKind::HistoryViewer, false),
];

/// Coding harnesses that can be launched through `omlx-cli launch <tool>` for local models.
const OMLX_ITEMS: [(&str, PaneTabKind); 4] = [
    ("Claude (oMLX)", PaneTabKind::Claude),
    ("Pi (oMLX)", PaneTabKind::Pi),
    ("Codex (oMLX)", PaneTabKind::Codex),
    ("Mistral Vibe (oMLX)", PaneTabKind::Vibe),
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
        let on_cloud = self.selected_cloud().is_some();
        let on_host = self.selected_host().is_some();
        let omlx_available = self.core.read(cx).omlx_available && !on_cloud && !on_host;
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
                            if on_cloud && !super::cloud_worktrees::offered_in_cloud(kind, resume) {
                                continue;
                            }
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
                        if omlx_available {
                            menu = menu.separator().label("oMLX (local models)");
                            for (label, kind) in OMLX_ITEMS {
                                let (view, pane_id) = (view.clone(), pane_id.clone());
                                menu = menu.item(
                                    PopupMenuItem::new(label)
                                        .icon(Icon::new(tab_icon(kind)))
                                        .on_click(move |_, window, cx| {
                                            let (view, pane_id) = (view.clone(), pane_id.clone());
                                            window.defer(cx, move |window, cx| {
                                                let _ = view.update(cx, |this, cx| {
                                                    this.open_tab_in_pane_with_omlx(
                                                        &pane_id, kind, false, true, window, cx,
                                                    )
                                                });
                                            });
                                        }),
                                );
                            }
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
        self.open_tab_in_pane_with_omlx(pane_id, kind, resume, false, window, cx);
    }

    /// Open a tab of a kind in one pane, optionally launching through oMLX.
    pub(super) fn open_tab_in_pane_with_omlx(
        &mut self,
        pane_id: &str,
        kind: PaneTabKind,
        resume: bool,
        use_omlx: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(path) = self.selected.clone() {
            self.focused_panes.insert(path, pane_id.to_owned());
        }
        self.open_tab_of_kind_with_omlx(kind, resume, use_omlx, false, window, cx);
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
        self.open_tab_of_kind_with_omlx(kind, resume, false, split, window, cx);
    }

    /// Open a tab of a kind, optionally launching through oMLX, in the pane in
    /// front or in a new pane beside it.
    pub(super) fn open_tab_of_kind_with_omlx(
        &mut self,
        kind: PaneTabKind,
        resume: bool,
        use_omlx: bool,
        split: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if use_omlx {
            if self.selected_cloud().is_some() {
                self.notice.set(
                    "oMLX local models are not available for a Claude Cloud session.".to_owned(),
                );
                cx.notify();
                return;
            }
            if self.selected_host().is_some() {
                self.notice.set(
                    "oMLX local models are only available on this Mac, not on SSH hosts."
                        .to_owned(),
                );
                cx.notify();
                return;
            }
        }
        if self.tab_refused_on_cloud(kind, cx) {
            return;
        }
        let mut tab =
            if use_omlx { default_omlx_tab(kind) } else { default_worktree_tab(Some(kind)) };
        tab.resume = resume;
        if split {
            return self.split_pane_with(tab, window, cx);
        }
        if let Some(pane_id) = self.current_pane(cx).map(|pane| pane.id.clone()) {
            self.add_tab(&pane_id, tab, window, cx);
        }
    }

    /// The title bar: the window's buttons, the sidebar's switch, the
    /// app's name and the notification silence toggle. It is also what
    /// the window is dragged by.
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
        let right = div()
            .w(px(112.))
            .flex_none()
            .pr_2()
            .flex()
            .items_center()
            .justify_end()
            .gap_1()
            .child(self.render_ticket_pickup_toggle(cx))
            .child(self.render_pr_auto_review_toggle(cx))
            .child(self.render_notifications_toggle(cx));
        TitleBar::new().child(left).child(title).child(right).into_any_element()
    }

    /// How automatic pickup is doing in all repositories together.
    fn auto_pickup_overview(&self, cx: &App) -> AutoPickupOverview {
        let core = self.core.read(cx);
        if core.auto_pickup_disabled() {
            return AutoPickupOverview::Disabled;
        }
        if core.auto_pickup_repos().next().is_none() {
            return AutoPickupOverview::Unused;
        }
        let mut checked = core
            .auto_pickup_repos()
            .filter(|(_, tracker)| !core.auto_pickup_paused(*tracker))
            .peekable();
        if checked.peek().is_none() {
            return AutoPickupOverview::Paused;
        }
        checked
            .find_map(|(repo, tracker)| {
                let error = core.linear_auto.status.get(&repo.path)?.last_error.clone()?;
                Some(AutoPickupOverview::Failing { tracker, repo: repo.name.clone(), error })
            })
            .unwrap_or(AutoPickupOverview::On)
    }

    /// The tracker whose page in Settings has what the title bar shows: the
    /// one that fails, or else ptrack if no repository uses Linear.
    fn auto_pickup_settings_tracker(&self, cx: &App) -> IssueTracker {
        if let AutoPickupOverview::Failing { tracker, .. } = self.auto_pickup_overview(cx) {
            return tracker;
        }
        let core = self.core.read(cx);
        let mut used: Vec<_> = core.auto_pickup_repos().map(|(_, tracker)| tracker).collect();
        if used.is_empty() {
            // Settings of a repository that was removed are kept until a restart.
            let settings = core.repos.iter().filter_map(|repo| core.repo_settings.get(&repo.path));
            used = settings.filter_map(RepoSettings::chosen_tracker).collect();
        }
        if !used.is_empty() && !used.contains(&IssueTracker::Linear) {
            IssueTracker::Ptrack
        } else {
            IssueTracker::Linear
        }
    }

    /// The automatic ticket pickup toggle in the upper-right of the title bar:
    /// left-click switches pickup off or on for every repository, from Linear
    /// and ptrack alike; right-click opens the tracker's page in Settings.
    /// Agents already at work on a ticket are left to it.
    fn render_ticket_pickup_toggle(&self, cx: &mut Context<Self>) -> AnyElement {
        let overview = self.auto_pickup_overview(cx);
        let (icon, color, tooltip) = ticket_pickup_toggle_presentation(&overview);
        div()
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, window, cx| {
                    cx.stop_propagation();
                    let tracker = this.auto_pickup_settings_tracker(cx);
                    this.open_settings_on_page(tracker.key(), window, cx);
                }),
            )
            .child(
                Button::new("title-ticket-pickup")
                    .debug_selector(|| "title-ticket-pickup".to_owned())
                    .ghost()
                    .small()
                    .icon(Icon::new(icon).text_color(color))
                    .tooltip(tooltip.clone())
                    .accessibility_label(tooltip)
                    .toggled(overview != AutoPickupOverview::Disabled)
                    .on_click(cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        this.run_command("ticket-pickup.toggle", window, cx);
                    })),
            )
            .into_any_element()
    }

    /// The PR Auto-Review toggle in the upper-right of the title bar, next to
    /// the notifications toggle: left-click enables or disables auto-review
    /// globally (prompting if reviews are in progress); right-click opens
    /// Settings → PR Auto-Review.
    fn render_pr_auto_review_toggle(&self, cx: &mut Context<Self>) -> AnyElement {
        let (cfg, in_progress, last_poll_error) = {
            let core = self.core.read(cx);
            (
                core.config.pr_auto_review_config(),
                core.in_progress_auto_review_count(),
                core.pr_auto_review.last_poll_error.clone(),
            )
        };
        let (icon, color, toggled, tooltip) =
            pr_auto_review_toggle_presentation(&cfg, in_progress, last_poll_error.as_deref());
        div()
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, window, cx| {
                    cx.stop_propagation();
                    this.open_settings_on_page("pr-auto-review", window, cx);
                }),
            )
            .child(
                Button::new("title-pr-auto-review")
                    .debug_selector(|| "title-pr-auto-review".to_owned())
                    .ghost()
                    .small()
                    .icon(Icon::new(icon).text_color(color))
                    .tooltip(tooltip.clone())
                    .accessibility_label(tooltip)
                    .toggled(toggled)
                    .on_click(cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        this.run_command("pr-auto-review.toggle", window, cx);
                    })),
            )
            .into_any_element()
    }

    /// The bell toggle in the upper-right of the title bar: left-click
    /// silences or restores all notifications; right-click opens
    /// Settings → Notifications.
    fn render_notifications_toggle(&self, cx: &mut Context<Self>) -> AnyElement {
        let resolved = self.core.read(cx).notifications_config();
        let (icon, color, tooltip) = notifications_toggle_presentation(&resolved);
        div()
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, window, cx| {
                    cx.stop_propagation();
                    this.open_settings_on_page("notifications", window, cx);
                }),
            )
            .child(
                Button::new("title-notifications")
                    .debug_selector(|| "title-notifications".to_owned())
                    .ghost()
                    .small()
                    .icon(Icon::new(icon).text_color(color))
                    .tooltip(tooltip)
                    .accessibility_label(tooltip)
                    .toggled(!resolved.silenced)
                    .on_click(cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        this.run_command("notifications.toggle-silence", window, cx);
                    })),
            )
            .into_any_element()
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
        let omlx_available = self.core.read(cx).omlx_available;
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
                if omlx_available {
                    menu = menu.separator().label("oMLX (local models)");
                    for (label, kind) in OMLX_ITEMS {
                        let view = view.clone();
                        menu = menu.item(
                            PopupMenuItem::new(label).icon(Icon::new(tab_icon(kind))).on_click(
                                move |_, window, cx| {
                                    let view = view.clone();
                                    window.defer(cx, move |window, cx| {
                                        let _ = view.update(cx, |this, cx| {
                                            this.open_tab_of_kind_with_omlx(
                                                kind, false, true, split, window, cx,
                                            )
                                        });
                                    });
                                },
                            ),
                        );
                    }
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
            .child(super::run::scripts_button("toolbar-scripts", scripts, &view, &path, repo))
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
        let triage = self.pr_triage_open;
        let change_reviews = self.change_reviews.is_some();
        let architecture = self.architecture.is_some();
        let managing = self.worktree_manager_view().is_some();
        let sessions = self.session_manager_view().is_some();
        let comparing = self.fan_out_view.is_some();
        let scheduling = self.scheduled_work.is_some();
        let cloud = self.claude_cloud.is_some();
        let covered = review
            || triage
            || change_reviews
            || architecture
            || self.managing.is_some()
            || comparing
            || scheduling
            || cloud;
        let showing =
            |mode: SidebarMode| !covered && self.sidebar_visible && self.sidebar_mode == mode;
        let has_worktree = self.selected.is_some();
        let vcs =
            !covered && self.selected.as_ref().is_some_and(|path| self.vcs_mode.contains(path));
        let core = self.core.read(cx);
        let run =
            !covered && self.selected.as_ref().is_some_and(|path| core.run_pane_visible(path));
        // Who is waiting: the badge is red when someone needs an answer.
        let waiting: Vec<Activity> =
            core.attention.waiting().into_iter().map(|agent| agent.state).collect();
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
                tempest_core::keystroke::shortcut_label("Worktrees  ⌘1"),
                "sidebar.workspaces",
                showing(SidebarMode::Worktrees),
                true,
                theme::blue(),
                cx,
            ))
            .child(activity_button(
                IconName::FolderTree,
                tempest_core::keystroke::shortcut_label("Files  ⌘2"),
                "sidebar.files",
                showing(SidebarMode::Files),
                has_worktree,
                theme::blue(),
                cx,
            ))
            .child(activity_button(
                IconName::GitBranch,
                tempest_core::keystroke::shortcut_label("Version Control  ⌘5"),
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
                tempest_core::keystroke::shortcut_label("PR Review  ⌘4"),
                "dashboard-view",
                review,
                true,
                theme::blue(),
                cx,
            ))
            .child(activity_button(
                IconName::ListChecks,
                "PR Triage",
                "pr-triage",
                triage,
                true,
                theme::blue(),
                cx,
            ))
            .child(activity_button(
                IconName::FileSearch,
                "Change Reviews",
                "change-review.open",
                change_reviews,
                true,
                theme::blue(),
                cx,
            ))
            .child(activity_button(
                IconName::Network,
                "Architecture",
                "architecture.open",
                architecture,
                architecture || self.selected.is_some(),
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
            .child(activity_button(
                IconName::Cloud,
                "Claude Cloud Sessions",
                "claude-cloud",
                cloud,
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
                tempest_core::keystroke::shortcut_label("Settings  ⌘,"),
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
        // A menu whose items each run a command.
        let menu_of = |items: &'static [(&'static str, &'static str)]| {
            let view = cx.entity().downgrade();
            move |mut menu: PopupMenu, _: &mut Window, _: &mut Context<PopupMenu>| {
                for (label, command) in items {
                    let view = view.clone();
                    menu = menu.item(PopupMenuItem::new(*label).on_click(move |_, window, cx| {
                        let view = view.clone();
                        window.defer(cx, move |window, cx| {
                            let _ =
                                view.update(cx, |this, cx| this.run_command(command, window, cx));
                        });
                    }));
                }
                menu
            }
        };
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
                    .debug_selector(|| "sidebar-add-repo".to_owned())
                    .ghost()
                    .xsmall()
                    .icon(IconName::Plus)
                    .label("Add repository")
                    // Upwards, or it would cover the button.
                    .dropdown_menu_with_anchor(
                        Anchor::BottomLeft,
                        menu_of(&[
                            ("Existing Folder…", "add-repo"),
                            ("Clone from GitHub or URL…", "clone-repo"),
                            ("Create on GitHub…", "create-repo"),
                        ]),
                    ),
            )
            .child(div().flex_1())
            .child(
                Button::new("sidebar-more")
                    .ghost()
                    .small()
                    .icon(IconName::Ellipsis)
                    .tooltip("More")
                    .dropdown_menu_with_anchor(
                        Anchor::BottomRight,
                        menu_of(&[("Add SSH Host…", "add-host")]),
                    ),
            )
            .into_any_element()
    }
}

/// Icon, colour and tooltip for the title bar's notification silence toggle.
fn notifications_toggle_presentation(
    config: &ResolvedNotificationsConfig,
) -> (IconName, Hsla, &'static str) {
    let any_enabled = config.notify_on_needs_input || config.notify_on_turn_finished;
    if config.silenced {
        (
            IconName::BellOff,
            theme::overlay(),
            "Notifications silenced — click to restore (right-click for settings)",
        )
    } else if any_enabled {
        (
            IconName::Bell,
            theme::blue(),
            "Notifications enabled — click to silence all (right-click for settings)",
        )
    } else {
        (
            IconName::Bell,
            theme::subtext(),
            "Notifications off in settings — click to silence all (right-click for settings)",
        )
    }
}

/// Icon, colour and tooltip for the title bar's automatic ticket pickup toggle.
fn ticket_pickup_toggle_presentation(
    overview: &AutoPickupOverview,
) -> (IconName, Hsla, SharedString) {
    let (icon, color, state) = match overview {
        AutoPickupOverview::Disabled => {
            (IconName::ZapOff, theme::overlay(), "disabled globally".to_owned())
        }
        AutoPickupOverview::Unused => {
            (IconName::Zap, theme::subtext(), "not turned on for any repository".to_owned())
        }
        AutoPickupOverview::Paused => {
            (IconName::Zap, theme::subtext(), "paused in settings".to_owned())
        }
        AutoPickupOverview::Failing { repo, error, .. } => (
            IconName::Zap,
            theme::red(),
            format!("error in {repo}: {}", error.trim_end_matches('.')),
        ),
        AutoPickupOverview::On => (IconName::Zap, theme::blue(), "enabled".to_owned()),
    };
    let click = match overview {
        AutoPickupOverview::Disabled => "enable",
        _ => "disable globally",
    };
    let tooltip =
        format!("Automatic ticket pickup {state} — click to {click} (right-click for settings)");
    (icon, color, tooltip.into())
}

fn pr_auto_review_toggle_presentation(
    config: &tempest_core::config::PrAutoReviewConfig,
    in_progress: usize,
    last_poll_error: Option<&str>,
) -> (IconName, Hsla, bool, SharedString) {
    if !config.is_globally_enabled() {
        let tip = if in_progress > 0 {
            format!(
                "PR Auto-Review disabled globally ({in_progress} finishing) — click to enable (right-click for settings)"
            )
        } else {
            "PR Auto-Review disabled globally — click to enable (right-click for settings)"
                .to_owned()
        };
        (IconName::Bot, theme::overlay(), false, SharedString::from(tip))
    } else if in_progress > 0 {
        let tip = format!(
            "PR Auto-Review active ({in_progress} running) — click to disable globally (right-click for settings)"
        );
        (IconName::Bot, theme::green(), true, SharedString::from(tip))
    } else if config.is_active() {
        if let Some(err) = last_poll_error {
            let tip = format!(
                "PR Auto-Review polling error: {err} — click to disable globally (right-click for settings)"
            );
            (IconName::Bot, theme::red(), true, SharedString::from(tip))
        } else {
            (
                IconName::Bot,
                theme::blue(),
                true,
                SharedString::from(
                    "PR Auto-Review enabled — click to disable globally (right-click for settings)",
                ),
            )
        }
    } else {
        (
            IconName::Bot,
            theme::subtext(),
            false,
            SharedString::from(
                "PR Auto-Review off in settings — click to disable globally (right-click for settings)",
            ),
        )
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

#[cfg(test)]
mod tests {
    use gpui_kit::{AppContext, Modifiers, MouseButton, TestAppContext, VisualTestContext, px};
    use tempest_core::config::{
        AppConfig, IssueTracker, LinearRepoConfig, NotificationsConfig, RepoSettings,
        ResolvedNotificationsConfig,
    };

    use super::{
        AutoPickupOverview, notifications_toggle_presentation, ticket_pickup_toggle_presentation,
    };
    use crate::app_view::settings::page_index_for;
    use crate::app_view::test_support::{app_on_repo, eventually};
    use crate::theme;

    fn resolved(
        silenced: bool,
        notify_on_needs_input: bool,
        notify_on_turn_finished: bool,
    ) -> ResolvedNotificationsConfig {
        NotificationsConfig::resolve(Some(&NotificationsConfig {
            silenced: Some(silenced),
            notify_on_needs_input: Some(notify_on_needs_input),
            notify_on_turn_finished: Some(notify_on_turn_finished),
            ..Default::default()
        }))
    }

    #[test]
    fn notifications_toggle_presentation_matches_all_states() {
        let (icon, color, tip) = notifications_toggle_presentation(&resolved(false, true, true));
        assert_eq!(icon.path().as_ref(), "icons/bell.svg");
        assert_eq!(color, theme::blue());
        assert!(tip.starts_with("Notifications enabled"));

        let (icon, color, tip) = notifications_toggle_presentation(&resolved(false, true, false));
        assert_eq!(icon.path().as_ref(), "icons/bell.svg");
        assert_eq!(color, theme::blue());
        assert!(tip.starts_with("Notifications enabled"));

        let (icon, color, tip) = notifications_toggle_presentation(&resolved(false, false, true));
        assert_eq!(icon.path().as_ref(), "icons/bell.svg");
        assert_eq!(color, theme::blue());
        assert!(tip.starts_with("Notifications enabled"));

        let (icon, color, tip) = notifications_toggle_presentation(&resolved(false, false, false));
        assert_eq!(icon.path().as_ref(), "icons/bell.svg");
        assert_eq!(color, theme::subtext());
        assert!(tip.starts_with("Notifications off in settings"));

        for (needs_input, turn_finished) in [(true, true), (false, false)] {
            let (icon, color, tip) =
                notifications_toggle_presentation(&resolved(true, needs_input, turn_finished));
            assert_eq!(icon.path().as_ref(), "icons/bell-off.svg");
            assert_eq!(color, theme::overlay());
            assert!(tip.starts_with("Notifications silenced"));
        }
    }

    #[test]
    fn ticket_pickup_toggle_presentation_matches_all_states() {
        let shown = |overview: AutoPickupOverview| {
            let (icon, color, tip) = ticket_pickup_toggle_presentation(&overview);
            (icon.path().to_string(), color, tip.to_string())
        };
        let (icon, color, tip) = shown(AutoPickupOverview::On);
        assert_eq!((icon.as_str(), color), ("icons/zap.svg", theme::blue()));
        assert!(tip.contains("enabled — click to disable globally"), "{tip}");

        let (icon, color, tip) = shown(AutoPickupOverview::Disabled);
        assert_eq!((icon.as_str(), color), ("icons/zap-off.svg", theme::overlay()));
        assert!(tip.contains("disabled globally — click to enable"), "{tip}");

        let (icon, color, tip) = shown(AutoPickupOverview::Unused);
        assert_eq!((icon.as_str(), color), ("icons/zap.svg", theme::subtext()));
        assert!(tip.contains("not turned on for any repository"), "{tip}");

        let (icon, color, tip) = shown(AutoPickupOverview::Paused);
        assert_eq!((icon.as_str(), color), ("icons/zap.svg", theme::subtext()));
        assert!(tip.contains("paused in settings"), "{tip}");

        let (icon, color, tip) = shown(AutoPickupOverview::Failing {
            tracker: IssueTracker::Ptrack,
            repo: "web".into(),
            error: "Not connected.".into(),
        });
        assert_eq!((icon.as_str(), color), ("icons/zap.svg", theme::red()));
        assert!(tip.contains("error in web: Not connected — click to disable"), "{tip}");
    }

    #[gpui_kit::test]
    fn title_bar_ticket_pickup_toggle_clicks_and_opens_settings(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        let config_file = core.read_with(cx, |core, _| core.paths.config_file());
        let kept_off = || {
            let text = std::fs::read_to_string(&config_file).unwrap_or_default();
            text.contains("\"autoPickupDisabled\": true")
        };

        cx.run_until_parked();
        let bounds = cx.debug_bounds("title-ticket-pickup").expect("the toggle is drawn");
        let reviews = cx.debug_bounds("title-pr-auto-review").expect("the one beside it is drawn");
        let bell = cx.debug_bounds("title-notifications").expect("the bell is drawn");
        assert!(bounds.origin.y < px(34.), "it sits in the title bar: {bounds:?}");
        assert!(bounds.right() <= reviews.left() && reviews.right() <= bell.left());
        assert_eq!(bounds.size, bell.size, "there is room for all three");

        cx.simulate_click(bounds.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(core.read_with(cx, |core, _| core.auto_pickup_disabled()));
        eventually(cx, "switched off in config.json", |_| kept_off());
        cx.simulate_click(bounds.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(!core.read_with(cx, |core, _| core.auto_pickup_disabled()));
        eventually(cx, "switched on in config.json", |_| !kept_off());

        // Right-click opens the page of the tracker in use, and switches nothing.
        for (tracker, page) in [(IssueTracker::Linear, "linear"), (IssueTracker::Ptrack, "ptrack")]
        {
            core.update(cx, |core, _| {
                let path = core.repos[0].path.clone();
                core.repo_settings.entry(path).or_default().issue_tracker = Some(tracker);
            });
            cx.simulate_mouse_down(bounds.center(), MouseButton::Right, Modifiers::default());
            cx.simulate_mouse_up(bounds.center(), MouseButton::Right, Modifiers::default());
            cx.run_until_parked();
            let state = view.read_with(cx, |app, _| app.settings_state.clone().expect("settings"));
            assert_eq!(
                Some(state.read_with(cx, |state, _| state.selected_index().page_ix)),
                page_index_for(page)
            );
            view.update_in(cx, |app, _, cx| app.close_settings(cx));
            cx.run_until_parked();
        }
        assert!(!core.read_with(cx, |core, _| core.auto_pickup_disabled()));
    }

    #[gpui_kit::test]
    fn title_bar_shows_how_pickup_is_doing_in_all_repositories(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        let path = core.read_with(cx, |core, _| core.repos[0].path.clone());
        let name = core.read_with(cx, |core, _| core.repos[0].name.clone());
        let seen = |cx: &mut VisualTestContext| {
            view.read_with(cx, |app, cx| {
                (app.auto_pickup_overview(cx), app.auto_pickup_settings_tracker(cx))
            })
        };
        assert_eq!(seen(cx), (AutoPickupOverview::Unused, IssueTracker::Linear));

        // Chosen, but not on: it is still that tracker's page to look at.
        let settings = |on: bool| RepoSettings {
            issue_tracker: Some(IssueTracker::Ptrack),
            ptrack: Some(LinearRepoConfig { auto_pickup: Some(on), ..Default::default() }),
            ..Default::default()
        };
        core.update(cx, |core, _| core.repo_settings.insert(path.clone(), settings(false)));
        assert_eq!(seen(cx), (AutoPickupOverview::Unused, IssueTracker::Ptrack));
        // Settings from before there was a choice are Linear's, but count only
        // while their repository is listed.
        core.update(cx, |core, _| {
            let linear = Some(LinearRepoConfig { auto_pickup: Some(false), ..Default::default() });
            let older = RepoSettings { linear, ..Default::default() };
            core.repo_settings.insert("/older".into(), older);
        });
        assert_eq!(seen(cx), (AutoPickupOverview::Unused, IssueTracker::Ptrack));
        core.update(cx, |core, _| {
            let mut older = core.repos[0].clone();
            older.id = "older".into();
            older.path = "/older".into();
            core.repos.push(older);
        });
        assert_eq!(seen(cx), (AutoPickupOverview::Unused, IssueTracker::Linear));
        core.update(cx, |core, _| core.repo_settings.insert(path.clone(), settings(true)));
        assert_eq!(seen(cx), (AutoPickupOverview::On, IssueTracker::Ptrack));

        core.update(cx, |core, _| {
            core.linear_auto.status.entry(path.clone()).or_default().last_error =
                Some("Not connected.".into());
        });
        let failing = AutoPickupOverview::Failing {
            tracker: IssueTracker::Ptrack,
            repo: name,
            error: "Not connected.".into(),
        };
        assert_eq!(seen(cx), (failing, IssueTracker::Ptrack));

        // An error from before a pause says nothing about now.
        core.update(cx, |core, cx| core.set_auto_pickup_paused(IssueTracker::Ptrack, true, cx));
        assert_eq!(seen(cx), (AutoPickupOverview::Paused, IssueTracker::Ptrack));
        view.update(cx, |app, cx| app.set_auto_pickup_enabled(false, cx));
        assert_eq!(seen(cx), (AutoPickupOverview::Disabled, IssueTracker::Ptrack));
    }

    #[gpui_kit::test]
    fn title_bar_notification_toggle_clicks_and_opens_settings(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        let config_file = core.read_with(cx, |core, _| core.paths.config_file());

        cx.run_until_parked();
        let bounds =
            cx.debug_bounds("title-notifications").expect("title bar notification toggle is drawn");
        let viewport = cx.update(|window, _| window.viewport_size());
        assert!(bounds.origin.y < px(34.), "toggle should sit inside the title bar: {bounds:?}");
        assert!(
            bounds.center().x > viewport.width / 2.,
            "toggle should sit on the upper-right of the title bar: {bounds:?} in {viewport:?}"
        );

        assert!(!core.read_with(cx, |core, _| core.notifications_config().silenced));

        // Left-click silences notifications and persists the setting.
        cx.simulate_click(bounds.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(core.read_with(cx, |core, _| core.notifications_config().silenced));
        eventually(cx, "silenced=true saved to config.json", |_| {
            let text = std::fs::read_to_string(&config_file).unwrap_or_default();
            text.contains("\"silenced\": true")
        });

        // Second left-click restores notifications.
        cx.simulate_click(bounds.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(!core.read_with(cx, |core, _| core.notifications_config().silenced));
        eventually(cx, "silenced=false saved to config.json", |_| {
            let text = std::fs::read_to_string(&config_file).unwrap_or_default();
            text.contains("\"silenced\": false")
        });

        // Right-click opens Settings directly on the Notifications page.
        let notif_page = page_index_for("notifications").expect("notifications settings page");
        cx.simulate_mouse_down(bounds.center(), MouseButton::Right, Modifiers::default());
        cx.simulate_mouse_up(bounds.center(), MouseButton::Right, Modifiers::default());
        cx.run_until_parked();
        assert!(view.read_with(cx, |app, _| app.settings_open));
        let settings_state =
            view.read_with(cx, |app, _| app.settings_state.clone().expect("settings state"));
        assert_eq!(
            settings_state.read_with(cx, |state, _| state.selected_index().page_ix),
            notif_page
        );

        // Switching away via a search query (which hides Notifications) and
        // reopening via the bell clears the search and selects Notifications.
        let diag_page = page_index_for("diagnostics").expect("diagnostics settings page");
        view.update_in(cx, |_, window, cx| {
            settings_state.update(cx, |state, cx| {
                state.set_query("slowTaskThresholdMs", window, cx);
            });
        });
        cx.run_until_parked();
        assert_eq!(
            settings_state.read_with(cx, |state, _| state.selected_index().page_ix),
            diag_page
        );
        view.update_in(cx, |app, _, cx| app.close_settings(cx));
        cx.run_until_parked();
        cx.simulate_mouse_down(bounds.center(), MouseButton::Right, Modifiers::default());
        cx.simulate_mouse_up(bounds.center(), MouseButton::Right, Modifiers::default());
        cx.run_until_parked();
        assert!(view.read_with(cx, |app, _| app.settings_open));
        assert_eq!(
            settings_state.read_with(cx, |state, _| state.selected_index().page_ix),
            notif_page
        );
    }

    #[gpui_kit::test]
    fn title_bar_notification_toggle_syncs_across_windows_and_routes_settings(
        cx: &mut TestAppContext,
    ) {
        let (_scratch, view1, cx) = app_on_repo(cx);
        let core = view1.read_with(cx, |app, _| app.core.clone());

        view1.update_in(cx, |app, window, cx| app.run_command("window.new", window, cx));
        eventually(cx, "second window opened", |cx| {
            core.read_with(cx, |core, _| core.windows.len() == 2)
        });
        let (handle2, view2) = core.read_with(cx, |core, _| {
            let record = &core.windows[1];
            (record.handle, record.view.upgrade().expect("window 2 view"))
        });

        // Toggling silence in Window 1 immediately reflects in Window 2's shared AppCore.
        view1.update_in(cx, |app, window, cx| {
            app.run_command("notifications.toggle-silence", window, cx);
        });
        cx.run_until_parked();
        assert!(view2.read_with(cx, |app, cx| app.core.read(cx).notifications_config().silenced));

        // Open Settings in Window 1 and filter to Diagnostics via search.
        let diag_page = page_index_for("diagnostics").expect("diagnostics settings page");
        view1.update_in(cx, |app, window, cx| app.run_command("open-settings", window, cx));
        cx.run_until_parked();
        let state1 =
            view1.read_with(cx, |app, _| app.settings_state.clone().expect("window 1 settings"));
        view1.update_in(cx, |_, window, cx| {
            state1.update(cx, |state, cx| {
                state.set_query("slowTaskThresholdMs", window, cx);
            });
        });
        cx.run_until_parked();
        assert_eq!(state1.read_with(cx, |state, _| state.selected_index().page_ix), diag_page);

        // Requesting Settings -> Notifications from Window 2 keeps Settings singleton in Window 1,
        // clears the active search filter, and jumps Window 1's Settings to the Notifications page.
        let _ = cx.update_window(handle2, |_, window, cx| {
            view2.update(cx, |app, cx| app.open_settings_on_page("notifications", window, cx));
        });
        cx.run_until_parked();
        let notif_page = page_index_for("notifications").expect("notifications settings page");
        assert!(view1.read_with(cx, |app, _| app.settings_open));
        assert!(!view2.read_with(cx, |app, _| app.settings_open));
        assert_eq!(state1.read_with(cx, |state, _| state.selected_index().page_ix), notif_page);
    }

    #[gpui_kit::test]
    fn settings_silence_change_updates_attention_effects(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());

        // Queue a pending debounced notification for a waiting background agent.
        core.update(cx, |core, _| {
            let config = core.notifications_config();
            let subject = tempest_core::attention::Subject {
                worktree_path: scratch.worktree.clone(),
                worktree_name: Some("repo".into()),
                kind: "claude".into(),
                label: None,
                notify_on_complete: true,
            };
            core.attention.observe(
                "term-pending",
                subject,
                Some(tempest_core::attention::Activity::NeedsInput),
                1_000,
                &config,
            );
        });
        assert!(
            core.read_with(cx, |core, _| core.attention.next_due().is_some()),
            "waiting agent should schedule a debounced notification"
        );

        // Turn silence on via change_config (the path Settings -> Notifications uses)
        // and verify attention.config_changed drops the pending notification.
        core.update(cx, |core, cx| {
            core.change_config(
                |config: &mut AppConfig| {
                    config
                        .notifications
                        .get_or_insert_with(NotificationsConfig::default)
                        .silenced = Some(true);
                },
                cx,
            );
        });
        assert!(core.read_with(cx, |core, _| core.notifications_config().silenced));
        assert!(
            core.read_with(cx, |core, _| core.attention.next_due().is_none()),
            "silencing via Settings must cancel pending debounced notifications"
        );
    }
}
