//! Settings, on GPUI Kit's Settings component: pages down the side, a
//! search, and fields that take effect as they are changed. Nothing here
//! follows tempest2's dialog.

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::setting::{
    SettingField, SettingGroup, SettingItem, SettingPage, Settings,
};
use gpui_kit::component::{Icon, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, MouseButton, SharedString, WeakEntity, div, px};
use tempest_core::config::{AppConfig, McpToolConfig, NotificationsConfig, SessionsOnQuit};
use tempest_core::types::PaneTabKind;

use super::AppView;
use crate::theme;

type Get<T> = fn(&AppConfig) -> T;
type Set<T> = fn(&mut AppConfig, T);

/// What new workspaces can open with, as the settings file names them
/// and as they are shown.
const PANE_KINDS: [(PaneTabKind, &str, &str); 9] = [
    (PaneTabKind::Claude, "claude", "Claude"),
    (PaneTabKind::Pi, "pi", "Pi"),
    (PaneTabKind::Codex, "codex", "Codex"),
    (PaneTabKind::Antigravity, "antigravity", "Antigravity"),
    (PaneTabKind::Shell, "shell", "Shell"),
    (PaneTabKind::Browser, "browser", "Browser"),
    (PaneTabKind::HistoryViewer, "history", "Chat History"),
    (PaneTabKind::PrDashboard, "review", "Code Review"),
    (PaneTabKind::KeymapHelp, "shortcuts", "Keyboard Shortcuts"),
];

impl AppView {
    /// Change the settings: at once here, and on disk soon after.
    pub(super) fn change_config(
        &mut self,
        change: impl FnOnce(&mut AppConfig),
        cx: &mut Context<Self>,
    ) {
        let quotas_were_off = self.config.subscription_quotas_disabled == Some(true);
        change(&mut self.config);
        self.sessions_on_quit = self.config.sessions_on_quit.unwrap_or(SessionsOnQuit::Keep);
        if quotas_were_off != (self.config.subscription_quotas_disabled == Some(true)) {
            self.refresh_subscriptions(false, cx);
        }
        cx.notify();
        let (Some(manager), config) = (self.manager.clone(), self.config.clone()) else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let saved = cx
                .background_executor()
                .spawn(async move { manager.lock().save_config(config) })
                .await;
            if let Err(error) = saved {
                let _ = this.update(cx, |this, cx| {
                    this.notice = Some(format!("Could not save the settings: {error}"));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// The settings, over the rest of the window, while they are open.
    pub(super) fn render_settings(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.settings_open {
            return None;
        }
        let view = cx.entity().downgrade();
        let close = cx.listener(|this, _, _, cx| {
            this.settings_open = false;
            cx.notify();
        });
        let header = div()
            .h(px(40.))
            .flex_none()
            .px_4()
            .flex()
            .items_center()
            .border_b_1()
            .border_color(theme::surface0())
            .child(
                div()
                    .flex_1()
                    .text_size(px(13.))
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .child("Settings"),
            )
            .child(
                Button::new("settings-close")
                    .ghost()
                    .small()
                    .icon(IconName::X)
                    .tooltip("Close")
                    .on_click(close),
            );
        let card = div()
            .w(px(880.))
            .max_w(gpui_kit::relative(0.92))
            .h(px(620.))
            .max_h(gpui_kit::relative(0.88))
            .flex()
            .flex_col()
            .rounded_lg()
            .border_1()
            .border_color(theme::surface1())
            .bg(theme::base())
            .text_size(px(13.))
            .shadow_xl()
            .overflow_hidden()
            .occlude()
            // A click inside is not a click on what is behind.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(header)
            .child(
                div().flex_1().min_h_0().child(
                    Settings::new("tempest-settings")
                        .small()
                        .sidebar_width(px(210.))
                        .pages(pages(&view)),
                ),
            );
        Some(
            div()
                .id("settings-backdrop")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .bg(gpui_kit::black().opacity(0.45))
                .occlude()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.settings_open = false;
                        cx.notify();
                    }),
                )
                .child(card)
                .into_any_element(),
        )
    }
}

fn read<T: Default>(view: &WeakEntity<AppView>, cx: &App, get: Get<T>) -> T {
    view.upgrade().map(|view| get(&view.read(cx).config)).unwrap_or_default()
}

fn write<T: 'static>(view: &WeakEntity<AppView>, cx: &mut App, set: Set<T>, value: T) {
    let _ = view.update(cx, |this, cx| this.change_config(|config| set(config, value), cx));
}

/// A switch for something that is on or off.
fn switch(view: &WeakEntity<AppView>, get: Get<bool>, set: Set<bool>) -> SettingField<bool> {
    let (reader, writer) = (view.clone(), view.clone());
    SettingField::switch(
        move |cx| read(&reader, cx, get),
        move |on, cx| write(&writer, cx, set, on),
    )
}

/// A choice among a few named values.
fn choice(
    view: &WeakEntity<AppView>,
    options: &[(&str, &str)],
    get: Get<SharedString>,
    set: Set<SharedString>,
) -> SettingField<SharedString> {
    let (reader, writer) = (view.clone(), view.clone());
    SettingField::dropdown(
        options.iter().map(|(value, label)| ((*value).into(), (*label).into())).collect(),
        move |cx| read(&reader, cx, get),
        move |value, cx| write(&writer, cx, set, value),
    )
}

/// A line of text; for a path, empty means "find it".
fn text(
    view: &WeakEntity<AppView>,
    get: Get<SharedString>,
    set: Set<SharedString>,
) -> SettingField<SharedString> {
    let (reader, writer) = (view.clone(), view.clone());
    SettingField::input(
        move |cx| read(&reader, cx, get),
        move |value, cx| write(&writer, cx, set, value),
    )
}

fn shown(path: &Option<String>) -> SharedString {
    path.clone().unwrap_or_default().into()
}

fn kept(text: SharedString) -> Option<String> {
    Some(text.trim().to_owned()).filter(|text| !text.is_empty())
}

fn notifications(config: &AppConfig) -> tempest_core::config::ResolvedNotificationsConfig {
    NotificationsConfig::resolve(config.notifications.as_ref())
}

fn notify(config: &mut AppConfig) -> &mut NotificationsConfig {
    config.notifications.get_or_insert_with(Default::default)
}

fn tools(config: &mut AppConfig) -> &mut McpToolConfig {
    config.mcp_tools.get_or_insert_with(Default::default)
}

fn tool_on(config: &AppConfig, get: fn(&McpToolConfig) -> Option<bool>) -> bool {
    config.mcp_tools.as_ref().and_then(get) != Some(false)
}

fn pages(view: &WeakEntity<AppView>) -> Vec<SettingPage> {
    let kinds: Vec<(&str, &str)> =
        PANE_KINDS.iter().map(|(_, value, label)| (*value, *label)).collect();
    let general = SettingPage::new("General")
        .icon(Icon::new(IconName::Settings2))
        .default_open(true)
        .group(
            SettingGroup::new()
                .title("Workspaces")
                .item(
                    SettingItem::new(
                        "New workspaces open with",
                        choice(
                            view,
                            &kinds,
                            |config| {
                                let kind = config.default_pane_kind.unwrap_or(PaneTabKind::Claude);
                                PANE_KINDS
                                    .iter()
                                    .find(|(candidate, _, _)| *candidate == kind)
                                    .map_or("claude", |(_, value, _)| value)
                                    .into()
                            },
                            |config, value| {
                                config.default_pane_kind = PANE_KINDS
                                    .iter()
                                    .find(|(_, candidate, _)| *candidate == value.as_ref())
                                    .map(|(kind, _, _)| *kind);
                            },
                        ),
                    )
                    .description("The first tab of a workspace that has none."),
                )
                .item(
                    SettingItem::new(
                        "Workspace root",
                        text(
                            view,
                            |config| config.workspace_root.clone().into(),
                            |config, value| {
                                if !value.trim().is_empty() {
                                    config.workspace_root = value.trim().to_owned();
                                }
                            },
                        ),
                    )
                    .description("Where new workspaces are made."),
                ),
        )
        .group(
            SettingGroup::new().title("Terminals").item(
                SettingItem::new(
                    "Keep terminals running when Tempest quits",
                    switch(
                        view,
                        |config| config.sessions_on_quit != Some(SessionsOnQuit::Stop),
                        |config, on| {
                            config.sessions_on_quit =
                                Some(if on { SessionsOnQuit::Keep } else { SessionsOnQuit::Stop })
                        },
                    ),
                )
                .description("Agents carry on, and are there when Tempest is opened again."),
            ),
        );

    let editor = SettingPage::new("Editor")
        .icon(Icon::new(IconName::FileCode))
        .group(
            SettingGroup::new()
                .title("Editing")
                .item(
                    SettingItem::new(
                        "Open files in",
                        choice(
                            view,
                            &[("nvim", "Neovim"), ("monaco", "Built-in editor")],
                            |config| match config.editor.as_deref() {
                                Some("monaco") => "monaco".into(),
                                _ => "nvim".into(),
                            },
                            |config, value| config.editor = Some(value.to_string()),
                        ),
                    )
                    .description("Neovim runs in a terminal tab."),
                )
                .item(SettingItem::new(
                    "Vim keys in the built-in editor",
                    switch(
                        view,
                        |config| config.monaco_vim_mode == Some(true),
                        |config, on| config.monaco_vim_mode = Some(on),
                    ),
                )),
        )
        .group(
            SettingGroup::new().title("Language servers").item(
                SettingItem::new(
                    "Start language servers for open files",
                    switch(
                        view,
                        |config| config.lsp_disabled != Some(true),
                        |config, on| config.lsp_disabled = Some(!on),
                    ),
                )
                .description("A repository can turn them off for itself in its own settings."),
            ),
        );

    let notifications_page = SettingPage::new("Notifications")
        .icon(Icon::new(IconName::Bell))
        .group(
            SettingGroup::new()
                .title("When to notify")
                .item(SettingItem::new(
                    "An agent needs input",
                    switch(
                        view,
                        |config| notifications(config).notify_on_needs_input,
                        |config, on| notify(config).notify_on_needs_input = Some(on),
                    ),
                ))
                .item(SettingItem::new(
                    "An agent finishes a turn",
                    switch(
                        view,
                        |config| notifications(config).notify_on_turn_finished,
                        |config, on| notify(config).notify_on_turn_finished = Some(on),
                    ),
                )),
        )
        .group(
            SettingGroup::new()
                .title("How")
                .item(SettingItem::new(
                    "Play a sound",
                    switch(
                        view,
                        |config| notifications(config).play_sound,
                        |config, on| notify(config).play_sound = Some(on),
                    ),
                ))
                .item(SettingItem::new(
                    "Count waiting agents on the Dock icon",
                    switch(
                        view,
                        |config| notifications(config).show_dock_badge,
                        |config, on| notify(config).show_dock_badge = Some(on),
                    ),
                ))
                .item(
                    SettingItem::new(
                        "Silence all notifications",
                        switch(
                            view,
                            |config| notifications(config).silenced,
                            |config, on| notify(config).silenced = Some(on),
                        ),
                    )
                    .description("Agents are still marked in the sidebar and the Attention list."),
                ),
        );

    let agents = SettingPage::new("Agents")
        .icon(Icon::new(IconName::Bot))
        .group(
            SettingGroup::new()
                .title("Tools offered to agents")
                .description("What agents running in Tempest may ask it to do.")
                .item(SettingItem::new(
                    "Show a web page",
                    switch(
                        view,
                        |config| tool_on(config, |tools| tools.show_webpage),
                        |config, on| tools(config).show_webpage = Some(on),
                    ),
                ))
                .item(SettingItem::new(
                    "Show a Mermaid diagram",
                    switch(
                        view,
                        |config| tool_on(config, |tools| tools.show_mermaid_diagram),
                        |config, on| tools(config).show_mermaid_diagram = Some(on),
                    ),
                ))
                .item(SettingItem::new(
                    "Show markdown",
                    switch(
                        view,
                        |config| tool_on(config, |tools| tools.show_markdown),
                        |config, on| tools(config).show_markdown = Some(on),
                    ),
                ))
                .item(SettingItem::new(
                    "Launch and message other agents",
                    switch(
                        view,
                        |config| tool_on(config, |tools| tools.agent_control),
                        |config, on| tools(config).agent_control = Some(on),
                    ),
                )),
        )
        .group(
            SettingGroup::new().title("Subscriptions").item(
                SettingItem::new(
                    "Show plan usage in the status bar",
                    switch(
                        view,
                        |config| config.subscription_quotas_disabled != Some(true),
                        |config, on| config.subscription_quotas_disabled = Some(!on),
                    ),
                )
                .description(
                    "Asks Claude, Codex and Antigravity how much of each plan is used, every five minutes.",
                ),
            ),
        );

    let path = |title: &'static str, get: Get<SharedString>, set: Set<SharedString>| {
        SettingItem::new(title, text(view, get, set))
    };
    let programs = SettingPage::new("Programs")
        .icon(Icon::new(IconName::SquareTerminal))
        .description("Where each program is. Left empty, it is looked for on your PATH.")
        .group(
            SettingGroup::new()
                .title("Version control")
                .item(path("git", |c| shown(&c.git_path), |c, v| c.git_path = kept(v)))
                .item(path("jj", |c| shown(&c.jj_path), |c, v| c.jj_path = kept(v)))
                .item(path("gh", |c| shown(&c.gh_path), |c, v| c.gh_path = kept(v))),
        )
        .group(
            SettingGroup::new()
                .title("Agents")
                .item(path("claude", |c| shown(&c.claude_path), |c, v| c.claude_path = kept(v)))
                .item(path("codex", |c| shown(&c.codex_path), |c, v| c.codex_path = kept(v)))
                .item(path("pi", |c| shown(&c.pi_path), |c, v| c.pi_path = kept(v)))
                .item(path(
                    "agy",
                    |c| shown(&c.antigravity_path),
                    |c, v| c.antigravity_path = kept(v),
                )),
        );

    vec![general, editor, notifications_page, agents, programs]
}
