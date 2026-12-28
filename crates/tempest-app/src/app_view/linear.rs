//! Settings → Linear: connecting Tempest to Linear ("Connect with Linear",
//! or a personal API key), seeing who it is connected as, and
//! disconnecting. The work is `tempest_linear`'s; this keeps what the page
//! shows and runs each step off the main thread.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::setting::{SettingField, SettingGroup, SettingItem, SettingPage};
use gpui_kit::component::{Disableable, Icon, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Context, Entity, Focusable, SharedString, WeakEntity, Window, div, px,
};
use tempest_core::config::{AppConfig, IssueTracker};
use tempest_linear::oauth::{SIGN_IN_TIMEOUT, SignIn};
use tempest_linear::{Connection, Credentials, LinearClient};

use super::AppView;
use super::core::AppCore;
use crate::theme;

/// What Settings → Linear shows.
#[derive(Default)]
pub(super) struct LinearSettings {
    /// How Tempest is connected; `None` until looked at.
    pub connection: Option<Result<Connection, String>>,
    /// Whether the active sign-in can update issue statuses (false for older
    /// read-only OAuth sign-ins).
    pub has_write_scope: bool,
    /// Set from "Connect with Linear" until that attempt has ended, even
    /// when cancelled (it still holds the loopback port until then); the
    /// flag cancels it.
    pub connecting: Option<Arc<AtomicBool>>,
    /// Checking a key, connecting via Claude, or disconnecting.
    pub busy: bool,
    /// Status text shown while `busy` is true (e.g. checking Claude connector).
    pub busy_message: Option<String>,
    /// Optional custom Claude MCP server name when connected via Claude.
    pub claude_mcp_server: Option<String>,
    /// Why the last attempt failed.
    pub error: Option<String>,
}

impl LinearSettings {
    /// Nothing under way: one step at a time, so two cannot both keep a
    /// sign-in, the slower one winning.
    pub fn idle(&self) -> bool {
        self.connecting.is_none() && !self.busy
    }

    /// A Connect with Linear attempt that was cancelled and has not ended.
    pub fn cancelling(&self) -> bool {
        self.connecting.as_ref().is_some_and(|flag| flag.load(Ordering::SeqCst))
    }
}

impl AppCore {
    fn linear_client(&self) -> LinearClient {
        self.trackers.linear.client().clone()
    }

    /// Look at the kept sign-in again (Keychain, so off this thread).
    #[cfg(test)]
    pub(super) fn load_linear_connection(&mut self, cx: &mut Context<Self>) {
        let auth = self.linear_client().auth().clone();
        cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_executor()
                .spawn(async move {
                    let conn = auth.connection().map_err(|error| error.to_string());
                    let writable = auth.has_write_scope().unwrap_or(false);
                    let claude_server = auth.claude_mcp_server().ok().flatten();
                    (conn, writable, claude_server)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                // A step under way says how it ended itself.
                if this.linear_settings.idle() {
                    this.linear_settings.connection = Some(loaded.0);
                    this.linear_settings.has_write_scope = loaded.1;
                    this.linear_settings.claude_mcp_server = loaded.2;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// "Connect with Linear": listen on the loopback, send the browser to
    /// Linear, and keep what comes back.
    pub(super) fn connect_linear(&mut self, cx: &mut Context<Self>) {
        if !self.linear_settings.idle() {
            return;
        }
        let client = self.linear_client();
        let port = self.linear_redirect_port;
        let cancelled = Arc::new(AtomicBool::new(false));
        self.linear_settings.connecting = Some(cancelled.clone());
        self.linear_settings.error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let endpoints = client.auth().endpoints().clone();
            let started = cx
                .background_executor()
                .spawn(async move {
                    SignIn::start_with(&endpoints, tempest_linear::oauth::CLIENT_ID, port)
                })
                .await;
            let outcome = match started {
                Ok(sign_in) => {
                    let url = sign_in.url.clone();
                    if this.update(cx, |this, cx| this.open_linear_page(&url, cx)).is_err() {
                        return;
                    }
                    cx.background_executor()
                        .spawn(async move {
                            let is_cancelled = || cancelled.load(Ordering::SeqCst);
                            // Kept before the browser is told it worked, and
                            // not at all once cancelled.
                            sign_in.finish_with(SIGN_IN_TIMEOUT, &is_cancelled, |credentials| {
                                let viewer = client.viewer_for(&credentials)?;
                                if is_cancelled() {
                                    return Err(tempest_linear::oauth::cancelled_error());
                                }
                                let writable = credentials.has_write_scope();
                                client.auth().save(credentials, Some(viewer.account()))?;
                                Ok((client.auth().connection()?, writable))
                            })
                        })
                        .await
                }
                Err(error) => Err(error),
            };
            let _ = this.update(cx, |this, cx| {
                this.linear_settings.connecting = None;
                match outcome {
                    Ok((connection, writable)) => {
                        this.linear_settings.connection = Some(Ok(connection));
                        this.linear_settings.has_write_scope = writable;
                        this.linear_settings.claude_mcp_server = None;
                        this.linear_auto.teams.linear = None;
                    }
                    // Cancelling says nothing more.
                    Err(tempest_linear::Error::SignIn(message))
                        if message.contains("cancelled") => {}
                    Err(error) => this.linear_settings.error = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Open Linear's approval page in the browser (tests watch instead).
    fn open_linear_page(&self, url: &str, cx: &mut Context<Self>) {
        #[cfg(test)]
        if let Some(browser) = &self.linear_browser {
            browser(url.to_owned());
            return;
        }
        cx.open_url(url);
    }

    /// Cancel Connect with Linear. The attempt ends on its own shortly
    /// (it lets go of the loopback port), and only then can another start.
    pub(super) fn cancel_linear_connect(&mut self, cx: &mut Context<Self>) {
        if let Some(cancelled) = &self.linear_settings.connecting {
            cancelled.store(true, Ordering::SeqCst);
        }
        cx.notify();
    }

    /// Check a pasted personal API key with Linear, then keep it.
    pub(super) fn save_linear_key(&mut self, key: String, cx: &mut Context<Self>) {
        let key = key.trim().to_owned();
        if key.is_empty() || !self.linear_settings.idle() {
            return;
        }
        self.linear_settings.busy = true;
        self.linear_settings.busy_message = Some("Checking API key…".into());
        self.linear_settings.error = None;
        cx.notify();
        let client = self.linear_client();
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let credentials = Credentials::ApiKey { key };
                    let viewer = client.viewer_for(&credentials)?;
                    client.auth().save(credentials, Some(viewer.account()))?;
                    client.auth().connection()
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.linear_settings.busy = false;
                this.linear_settings.busy_message = None;
                match outcome {
                    Ok(connection) => {
                        this.linear_settings.connection = Some(Ok(connection));
                        this.linear_settings.has_write_scope = true;
                        this.linear_settings.claude_mcp_server = None;
                        this.linear_auto.teams.linear = None;
                    }
                    Err(tempest_linear::Error::SignInExpired(..)) => {
                        this.linear_settings.error =
                            Some("Linear did not accept that key.".to_owned())
                    }
                    Err(error) => this.linear_settings.error = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Connect to Linear through Claude Code in JSON mode using Claude's
    /// configured Linear connector / MCP server.
    pub(super) fn connect_linear_via_claude(
        &mut self,
        mcp_server_input: String,
        cx: &mut Context<Self>,
    ) {
        if !self.linear_settings.idle() {
            return;
        }
        let mcp_server = match tempest_linear::claude::normalize_mcp_server_name(&mcp_server_input)
        {
            Ok(server) => server,
            Err(error) => {
                self.linear_settings.error = Some(error.to_string());
                cx.notify();
                return;
            }
        };
        self.linear_settings.busy = true;
        self.linear_settings.busy_message = Some("Checking Linear access via Claude…".into());
        self.linear_settings.error = None;
        cx.notify();
        let client = self.linear_client();
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let credentials = Credentials::Claude { mcp_server: mcp_server.clone() };
                    let viewer = client.viewer_for(&credentials)?;
                    client.auth().save(credentials, Some(viewer.account()))?;
                    Ok::<_, tempest_linear::Error>((client.auth().connection()?, mcp_server))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.linear_settings.busy = false;
                this.linear_settings.busy_message = None;
                match outcome {
                    Ok((connection, server)) => {
                        this.linear_settings.connection = Some(Ok(connection));
                        this.linear_settings.has_write_scope = true;
                        this.linear_settings.claude_mcp_server = server;
                        this.linear_auto.teams.linear = None;
                    }
                    Err(error) => this.linear_settings.error = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Revoke and forget the kept sign-in.
    pub(super) fn disconnect_linear(&mut self, cx: &mut Context<Self>) {
        if !self.linear_settings.idle() {
            return;
        }
        self.linear_settings.busy = true;
        self.linear_settings.busy_message = Some("Disconnecting…".into());
        self.linear_settings.error = None;
        cx.notify();
        let auth = self.linear_client().auth().clone();
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move { auth.disconnect().and_then(|()| auth.connection()) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.linear_settings.busy = false;
                this.linear_settings.busy_message = None;
                match outcome {
                    Ok(connection) => {
                        this.linear_settings.connection = Some(Ok(connection));
                        this.linear_settings.has_write_scope = false;
                        this.linear_settings.claude_mcp_server = None;
                        this.linear_auto.teams.linear = None;
                    }
                    Err(error) => this.linear_settings.error = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

/// Where a personal API key is pasted.
pub(super) fn key_input(window: &mut Window, cx: &mut Context<AppView>) -> Entity<InputState> {
    cx.new(|cx| InputState::new(window, cx).placeholder("lin_api_…").masked(true))
}

/// Optional custom Claude MCP server name for Linear connector mode.
pub(super) fn claude_server_input(
    window: &mut Window,
    cx: &mut Context<AppView>,
) -> Entity<InputState> {
    cx.new(|cx| {
        InputState::new(window, cx).placeholder("MCP server name (optional, auto-detected)")
    })
}

/// Global additional custom instructions for tickets picked up from `tracker`.
pub(super) fn instructions_input(
    tracker: IssueTracker,
    config: &AppConfig,
    window: &mut Window,
    cx: &mut Context<AppView>,
) -> Entity<TextareaState> {
    let initial = config.auto_pickup_instructions(tracker).unwrap_or_default().to_owned();
    let input = cx.new(|cx| {
        let mut state = TextareaState::new(window, cx).placeholder(
            "e.g. Run tempest review before committing, or open a draft PR when done.",
        );
        if !initial.is_empty() {
            state.set_value(initial, window, cx);
        }
        state
    });
    cx.subscribe(&input, |this, _, event: &InputEvent, cx| {
        if matches!(event, InputEvent::Blur) {
            this.save_pickup_instructions(cx);
        }
    })
    .detach();
    input
}

pub(super) fn linear_page(view: &WeakEntity<AppView>) -> SettingPage {
    let (account_view, key_view, claude_view) = (view.clone(), view.clone(), view.clone());
    SettingPage::new("Linear")
        .icon(Icon::new(IconName::CircleDot))
        .description(
            "Lets New Worktree start a worktree from a Linear issue (From Linear), updates issue statuses when creating or archiving worktrees, and continually picks up available tickets per repository.",
        )
        .group(
            SettingGroup::new().title("Account").item(
                SettingItem::render(move |_, _, cx| account_field(&account_view, cx))
                    .keywords(["linear", "connect", "sign in", "oauth", "account", "disconnect"]),
            ),
        )
        .group(
            SettingGroup::new()
                .title("Personal API key")
                .description(
                    "Instead of connecting, paste a personal API key from Linear (Settings → Security & access → Personal API keys). It is kept in your Keychain, and no agent is given it.",
                )
                .item(
                    SettingItem::render(move |_, _, cx| key_field(&key_view, cx))
                        .keywords(["linear", "api key", "token", "personal"]),
                ),
        )
        .group(
            SettingGroup::new()
                .title("Claude connector")
                .description(
                    "If you cannot sign in to Linear directly or create an API key, Tempest can fetch and update Linear data through Claude Code in JSON mode using your configured Linear connector or MCP server.",
                )
                .item(
                    SettingItem::render(move |_, _, cx| claude_field(&claude_view, cx)).keywords([
                        "linear",
                        "claude",
                        "connector",
                        "mcp",
                        "json",
                        "data mule",
                    ]),
                ),
        )
        .group(auto_pickup_group(view, IssueTracker::Linear))
}

/// Automatic pickup from `tracker`: the repositories that have it on, and what
/// their agents are told.
pub(super) fn auto_pickup_group(view: &WeakEntity<AppView>, tracker: IssueTracker) -> SettingGroup {
    let (auto_view, instructions_view) = (view.clone(), view.clone());
    let (reader, writer) = (view.clone(), view.clone());
    let everywhere = SettingField::switch(
        move |cx| {
            reader.upgrade().is_none_or(|app| !app.read(cx).core.read(cx).auto_pickup_disabled())
        },
        move |on, cx| {
            let _ = writer.update(cx, |app, cx| app.set_auto_pickup_enabled(on, cx));
        },
    );
    SettingGroup::new()
        .title("Automatic ticket pickup")
        .description(
            "Choose a repository's tracker, and configure status names, concurrency limits, per-repository instructions, and automatic pickup in Repository Settings (right-click a repository in the sidebar). A ticket labelled macos, linux or windows is only taken where that system runs: on this Mac, or on a connected host that takes new worktrees (Settings → SSH Hosts).",
        )
        .item(
            SettingItem::new("Enable automatic ticket pickup globally", everywhere).description(
                "The same switch as the lightning icon in the title bar. When off, no repository picks up tickets, from Linear or ptrack, whatever its own settings say. Agents already working on a ticket carry on.",
            ),
        )
        .item(
            SettingItem::render(move |_, _, cx| auto_pickup_field(&auto_view, tracker, cx))
                .keywords([
                    tracker.key(),
                    "auto",
                    "automatic",
                    "pickup",
                    "tickets",
                    "status",
                    "workflow",
                    "pr",
                    "pull request",
                ]),
        )
        .item(
            SettingItem::render(move |_, _, cx| instructions_field(&instructions_view, tracker, cx))
                .keywords([
                    tracker.key(),
                    "auto",
                    "automatic",
                    "automatic ticket pickup",
                    "pickup",
                    "worktree",
                    "additional instructions",
                    "extra instructions",
                    "custom instructions",
                    "prompt",
                ]),
        )
}

fn note(text: impl Into<SharedString>) -> gpui_kit::Div {
    div().text_size(px(12.)).text_color(theme::overlay()).child(text.into())
}

fn account_words(connection: &Connection) -> (bool, String) {
    let who = |account: &Option<tempest_linear::Account>| match account {
        Some(account) => format!("{} in {}", account.name, account.organization),
        None => "Linear".to_owned(),
    };
    match connection {
        Connection::NotConnected => (false, "Not connected.".into()),
        Connection::OAuth(account) => (true, format!("Connected as {}.", who(account))),
        Connection::ApiKey(account) => {
            (true, format!("Connected as {}, with a personal API key.", who(account)))
        }
        Connection::Claude(account) => {
            (true, format!("Connected as {}, via Claude.", who(account)))
        }
        Connection::Environment => {
            (true, "Using LINEAR_API_KEY from the environment Tempest started in.".into())
        }
    }
}

fn account_field(view: &WeakEntity<AppView>, cx: &App) -> AnyElement {
    let Some(app) = view.upgrade() else {
        return div().into_any_element();
    };
    let core = app.read(cx).core.read(cx);
    let state = &core.linear_settings;
    let mut body = div().w_full().flex().flex_col().gap_2();
    let core_entity = app.read(cx).core.clone();

    if state.connecting.is_some() {
        let cancel = core_entity.clone();
        body = body.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    note(if state.cancelling() {
                        "Cancelling…"
                    } else {
                        "Waiting for you to approve Tempest in your browser…"
                    })
                    .flex_1(),
                )
                .child(
                    Button::new("linear-cancel-connect")
                        .debug_selector(|| "linear-cancel-connect".to_owned())
                        .outline()
                        .xsmall()
                        .disabled(state.cancelling())
                        .label("Cancel")
                        .on_click(move |_, _, cx| {
                            cancel.update(cx, |core, cx| core.cancel_linear_connect(cx));
                        }),
                ),
        );
    } else {
        match &state.connection {
            None => body = body.child(note("Looking…")),
            Some(Err(error)) => {
                body = body
                    .child(div().text_size(px(12.)).text_color(theme::red()).child(error.clone()))
            }
            Some(Ok(connection)) => {
                let (connected, words) = account_words(connection);
                let color = if connected { theme::green() } else { theme::overlay() };
                let mut row = div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().size(px(7.)).flex_none().rounded_full().bg(color))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(12.))
                            .debug_selector(|| "linear-connection".to_owned())
                            .child(words),
                    );
                let kept = matches!(
                    connection,
                    Connection::OAuth(_) | Connection::ApiKey(_) | Connection::Claude(_)
                );
                if kept {
                    let disconnect = core_entity.clone();
                    row = row.child(
                        Button::new("linear-disconnect")
                            .debug_selector(|| "linear-disconnect".to_owned())
                            .outline()
                            .xsmall()
                            .disabled(state.busy)
                            .label("Disconnect")
                            .on_click(move |_, _, cx| {
                                disconnect.update(cx, |core, cx| core.disconnect_linear(cx));
                            }),
                    );
                } else {
                    let connect = core_entity.clone();
                    row = row.child(
                        Button::new("linear-connect")
                            .debug_selector(|| "linear-connect".to_owned())
                            .primary()
                            .xsmall()
                            .disabled(state.busy)
                            .label("Connect with Linear")
                            .on_click(move |_, _, cx| {
                                connect.update(cx, |core, cx| core.connect_linear(cx));
                            }),
                    );
                }
                body = body.child(row);
                if matches!(connection, Connection::OAuth(_)) && !state.has_write_scope {
                    let reconnect = core_entity.clone();
                    body = body.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .text_size(px(12.))
                                    .text_color(theme::yellow())
                                    .child(
                                        "This sign-in is read-only. Reconnect to let Tempest update issue statuses.",
                                    ),
                            )
                            .child(
                                Button::new("linear-reconnect-write")
                                    .debug_selector(|| "linear-reconnect-write".to_owned())
                                    .outline()
                                    .xsmall()
                                    .disabled(state.busy)
                                    .label("Reconnect")
                                    .on_click(move |_, _, cx| {
                                        reconnect.update(cx, |core, cx| core.connect_linear(cx));
                                    }),
                            ),
                    );
                }
                if matches!(connection, Connection::Claude(_))
                    && let Some(server) = &state.claude_mcp_server
                {
                    body = body.child(note(format!("Using Claude MCP server \"{server}\".")));
                }
                if !kept {
                    body = body.child(note(
                        "Opens Linear in your browser to approve Tempest (read and write, so Tempest can update issue statuses).",
                    ));
                }
            }
        }
    }
    if let Some(busy_msg) = &state.busy_message {
        body = body.child(note(busy_msg.clone()));
    }
    if let Some(error) = &state.error {
        body = body.child(div().text_size(px(12.)).text_color(theme::red()).child(error.clone()));
    }
    body.into_any_element()
}

fn auto_pickup_field(view: &WeakEntity<AppView>, tracker: IssueTracker, cx: &App) -> AnyElement {
    let Some(app) = view.upgrade() else {
        return div().into_any_element();
    };
    let core_entity = app.read(cx).core.clone();
    let core = core_entity.read(cx);
    let disabled = core.auto_pickup_disabled();
    let paused = core.linear_auto.paused[tracker];

    let enabled_repos: Vec<_> = core
        .repos
        .iter()
        .filter_map(|repo| {
            let cfg = core
                .repo_settings
                .get(&repo.path)
                .and_then(tempest_core::config::RepoSettings::auto_pickup)
                .filter(|(chosen, _)| *chosen == tracker)?
                .1
                .clone();
            let active = core.active_ticket_identifiers(&repo.id).len();
            let status = core.linear_auto.status.get(&repo.path).cloned();
            let in_flight = core.linear_auto.in_flight_repos.contains(&repo.path);
            Some((repo.clone(), cfg, active, status, in_flight))
        })
        .collect();

    if enabled_repos.is_empty() {
        return note(format!(
            "No repositories have automatic {tracker} ticket pickup enabled yet."
        ))
        .into_any_element();
    }

    let toggle_view = view.clone();
    let key = tracker.key();
    let mut body = div().w_full().flex().flex_col().gap_2().child(
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(note(if disabled {
                "Automatic ticket pickup is turned off for every repository."
            } else if paused {
                "Automatic ticket pickup is paused."
            } else {
                "Checking enabled repositories every minute and whenever a worktree is archived."
            }))
            .when(!disabled, |row| {
                row.child(
                    Button::new("auto-pause-toggle")
                        .debug_selector(move || format!("{key}-auto-pause-toggle"))
                        .outline()
                        .xsmall()
                        .label(if paused { "Resume" } else { "Pause" })
                        .on_click(move |_, _, cx| {
                            let _ = toggle_view.update(cx, |app, cx| {
                                if paused {
                                    app.save_pickup_instructions(cx);
                                }
                                app.core.update(cx, |core, cx| {
                                    core.set_auto_pickup_paused(tracker, !paused, cx);
                                });
                            });
                        }),
                )
            }),
    );

    for (idx, (repo, cfg, active, status, in_flight)) in enabled_repos.into_iter().enumerate() {
        let max = cfg.effective_max_concurrent();
        let team = cfg.effective_team_key().unwrap_or("Any team");
        let avail = cfg.effective_available_status();
        let in_prog = if cfg.should_move_to_in_progress() {
            cfg.effective_in_progress_status()
        } else {
            "unchanged"
        };
        let done =
            if cfg.should_move_to_done() { cfg.effective_done_status() } else { "unchanged" };
        let has_repo_instructions = cfg
            .extra_prompt
            .as_deref()
            .and_then(tempest_core::issue::sanitize_instructions)
            .is_some();
        let mut summary = format!("{team} · {avail} → {in_prog} → {done}");
        if cfg.should_request_pr() {
            summary.push_str(" · Requests PR");
        }
        if has_repo_instructions {
            summary.push_str(" · Custom instructions");
        }
        let error = status.as_ref().and_then(|s| s.last_error.clone());
        let waiting = status.as_ref().and_then(|s| s.waiting.clone());
        let repo_for_settings = repo.clone();
        let settings_view = view.clone();
        let repo_path = repo.path.clone();
        let check_view = view.clone();
        body = body.child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .p_2()
                .rounded_md()
                .bg(theme::mantle())
                .border_1()
                .border_color(theme::surface1())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(12.))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .truncate()
                                .child(repo.name.clone()),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(theme::overlay())
                                .child(format!("{active}/{max} active")),
                        )
                        .child(
                            Button::new(SharedString::from(format!("auto-settings-{idx}")))
                                .debug_selector(move || format!("{key}-auto-settings-{idx}"))
                                .outline()
                                .xsmall()
                                .label("Settings…")
                                .on_click(move |_, window, cx| {
                                    let repo = repo_for_settings.clone();
                                    let _ = settings_view.update(cx, |app, cx| {
                                        app.save_pickup_instructions(cx);
                                        app.open_repo_settings(repo, window, cx);
                                    });
                                }),
                        )
                        .child(
                            Button::new(SharedString::from(format!("auto-check-{idx}")))
                                .outline()
                                .xsmall()
                                .disabled(disabled || paused || in_flight)
                                .label(if in_flight { "Checking…" } else { "Check Now" })
                                .on_click(move |_, _, cx| {
                                    let path = repo_path.clone();
                                    let _ = check_view.update(cx, |app, cx| {
                                        app.save_pickup_instructions(cx);
                                        app.core.update(cx, |core, cx| {
                                            core.trigger_linear_pickup_for_repo(&path, true, cx);
                                        });
                                    });
                                }),
                        ),
                )
                .child(note(summary))
                .children(
                    error.map(|err| div().text_size(px(11.)).text_color(theme::red()).child(err)),
                )
                .children(
                    waiting.map(|wait| {
                        div().text_size(px(11.)).text_color(theme::yellow()).child(wait)
                    }),
                ),
        );
    }

    body.into_any_element()
}

fn instructions_field(view: &WeakEntity<AppView>, tracker: IssueTracker, cx: &App) -> AnyElement {
    let Some(app) = view.upgrade() else {
        return div().into_any_element();
    };
    let Some(input) = app.read(cx).pickup_instructions_inputs[tracker].clone() else {
        return div().into_any_element();
    };
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap_1p5()
        .child(
            div()
                .text_size(px(12.))
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .child("Additional instructions"),
        )
        .child(note(format!(
            "Appended to the initial agent prompt for every {tracker} ticket picked up automatically across all repositories, before any repository-specific instructions in Repository Settings.",
        )))
        .child(
            div()
                .debug_selector(move || format!("{}-global-instructions", tracker.key()))
                .h(px(100.))
                .rounded_md()
                .border_1()
                .border_color(theme::surface1())
                .overflow_hidden()
                .child(Textarea::new(&input).appearance(false).h(px(100.))),
        )
        .into_any_element()
}

fn key_field(view: &WeakEntity<AppView>, cx: &App) -> AnyElement {
    let Some(app) = view.upgrade() else {
        return div().into_any_element();
    };
    let app_ref = app.read(cx);
    let Some(input) = app_ref.linear_key_input.clone() else {
        return div().into_any_element();
    };
    let busy = !app_ref.core.read(cx).linear_settings.idle();
    let save = view.clone();
    div()
        .w_full()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .flex_1()
                .rounded_md()
                .border_1()
                .border_color(theme::surface1())
                .child(Input::new(&input).appearance(false)),
        )
        .child(
            Button::new("linear-save-key")
                .debug_selector(|| "linear-save-key".to_owned())
                .outline()
                .xsmall()
                .disabled(busy)
                .label("Save")
                .on_click(move |_, window, cx| {
                    let _ = save.update(cx, |this, cx| this.save_linear_key(window, cx));
                }),
        )
        .into_any_element()
}

fn claude_field(view: &WeakEntity<AppView>, cx: &App) -> AnyElement {
    let Some(app) = view.upgrade() else {
        return div().into_any_element();
    };
    let app_ref = app.read(cx);
    let Some(input) = app_ref.linear_claude_server_input.clone() else {
        return div().into_any_element();
    };
    let core = app_ref.core.read(cx);
    let busy = !core.linear_settings.idle();
    let is_claude = matches!(core.linear_settings.connection, Some(Ok(Connection::Claude(_))));
    let connect = view.clone();
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap_1p5()
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .rounded_md()
                        .border_1()
                        .border_color(theme::surface1())
                        .child(Input::new(&input).appearance(false)),
                )
                .child(
                    Button::new("linear-use-claude")
                        .debug_selector(|| "linear-use-claude".to_owned())
                        .outline()
                        .xsmall()
                        .disabled(busy)
                        .label(if is_claude { "Reconnect via Claude" } else { "Use Claude" })
                        .on_click(move |_, _, cx| {
                            let _ = connect.update(cx, |this, cx| {
                                this.connect_linear_via_claude(cx);
                            });
                        }),
                ),
        )
        .child(note(
            "Leave the server name blank for standard Linear connectors (Claude.ai Linear, linear-server, linear). Runs Claude with local file and shell tools disabled.",
        ))
        .into_any_element()
}

impl AppView {
    /// Switch automatic ticket pickup on or off for every repository.
    pub(super) fn set_auto_pickup_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        // The first tickets go by what is typed in Settings. Once it is closed
        // its inputs can be older than what another window kept.
        if enabled && self.settings_open {
            self.save_pickup_instructions(cx);
        }
        self.change_config(|config| config.auto_pickup_disabled = (!enabled).then_some(true), cx);
    }

    /// Keep what is typed as each tracker's instructions for automatic pickup.
    pub(super) fn save_pickup_instructions(&mut self, cx: &mut Context<Self>) {
        for tracker in IssueTracker::ALL {
            let Some(input) = &self.pickup_instructions_inputs[tracker] else {
                continue;
            };
            let next = tempest_core::issue::sanitize_instructions(&input.read(cx).value());
            if next.as_deref() != self.core.read(cx).config.auto_pickup_instructions(tracker) {
                self.change_config(|config| config.set_auto_pickup_instructions(tracker, next), cx);
            }
        }
    }

    /// Show the instructions as they are kept: another window may have
    /// changed them since Settings was last open.
    pub(super) fn show_pickup_instructions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for tracker in IssueTracker::ALL {
            let Some(input) = self.pickup_instructions_inputs[tracker].clone() else {
                continue;
            };
            let kept =
                |text: &str| tempest_core::issue::sanitize_instructions(text).unwrap_or_default();
            let expected = self.core.read(cx).config.auto_pickup_instructions(tracker);
            let expected = kept(expected.unwrap_or_default());
            if kept(&input.read(cx).value()) != expected {
                input.update(cx, |input, cx| input.set_value(expected, window, cx));
            }
        }
    }

    fn save_linear_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(input) = self.linear_key_input.clone() else {
            return;
        };
        let key = input.read(cx).value().to_string();
        input.update(cx, |input, cx| input.set_value("", window, cx));
        self.core.update(cx, |core, cx| core.save_linear_key(key, cx));
    }

    fn connect_linear_via_claude(&mut self, cx: &mut Context<Self>) {
        let server = self
            .linear_claude_server_input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default();
        self.core.update(cx, |core, cx| core.connect_linear_via_claude(server, cx));
    }

    /// Load the saved Linear connection for Settings and prefill the optional
    /// Claude MCP server input when a saved custom server name exists.
    pub(super) fn load_linear_connection_for_settings(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let auth = self.core.read(cx).trackers.linear.client().auth().clone();
        cx.spawn_in(window, async move |this, cx| {
            let loaded = cx
                .background_executor()
                .spawn(async move {
                    let conn = auth.connection().map_err(|error| error.to_string());
                    let writable = auth.has_write_scope().unwrap_or(false);
                    let claude_server = auth.claude_mcp_server().ok().flatten();
                    (conn, writable, claude_server)
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                let mut synced_server = None;
                this.core.update(cx, |core, cx| {
                    if core.linear_settings.idle() {
                        core.linear_settings.connection = Some(loaded.0);
                        core.linear_settings.has_write_scope = loaded.1;
                        core.linear_settings.claude_mcp_server = loaded.2.clone();
                        synced_server = Some(loaded.2.unwrap_or_default());
                        cx.notify();
                    }
                });
                if let Some(expected) = synced_server
                    && let Some(input) = this.linear_claude_server_input.clone()
                    && !input.read(cx).focus_handle(cx).is_focused(window)
                    && input.read(cx).value().trim() != expected
                {
                    input.update(cx, |input, cx| input.set_value(expected, window, cx));
                }
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_view::test_support::{app_on_repo, eventually};
    use gpui_kit::TestAppContext;
    use tempest_linear::credentials::MemoryStore;
    use tempest_linear::fake::FakeLinear;
    use tempest_linear::{Auth, LinearIssueProvider};

    fn connection(app: &AppView, cx: &App) -> Option<Result<Connection, String>> {
        app.core.read(cx).linear_settings.connection.clone()
    }

    #[gpui_kit::test]
    fn connect_with_linear_disconnect_and_use_a_key(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let fake = Arc::new(FakeLinear::start());
        let auth = Auth::new(Arc::new(MemoryStore::default()), fake.endpoints.clone());
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.trackers.linear = LinearIssueProvider::new(LinearClient::new(auth));
                core.linear_redirect_port = 0;
                // The person approves in the browser.
                let fake = fake.clone();
                core.linear_browser = Some(Arc::new(move |url| {
                    let fake = fake.clone();
                    std::thread::spawn(move || fake.approve(&url));
                }));
                core.load_linear_connection(cx);
            });
        });
        eventually(cx, "not connected yet", |cx| {
            view.read_with(cx, |app, cx| {
                matches!(connection(app, cx), Some(Ok(Connection::NotConnected)))
            })
        });

        view.update(cx, |app, cx| app.core.update(cx, |core, cx| core.connect_linear(cx)));
        eventually(cx, "connected through Linear's sign-in", |cx| {
            view.read_with(cx, |app, cx| {
                matches!(
                    connection(app, cx),
                    Some(Ok(Connection::OAuth(Some(account)))) if account.organization == "Acme"
                ) && app.core.read(cx).linear_settings.connecting.is_none()
            })
        });
        let words =
            view.read_with(cx, |app, cx| account_words(&connection(app, cx).unwrap().unwrap()).1);
        assert_eq!(words, "Connected as Matt in Acme.");

        // Linear cannot be told: still connected, and the page says why.
        fake.fail_revocations(true);
        view.update(cx, |app, cx| app.core.update(cx, |core, cx| core.disconnect_linear(cx)));
        eventually(cx, "disconnect refused", |cx| {
            view.read_with(cx, |app, cx| {
                let settings = &app.core.read(cx).linear_settings;
                !settings.busy
                    && settings
                        .error
                        .as_deref()
                        .is_some_and(|error| error.starts_with("Tempest is still connected"))
            })
        });
        view.read_with(cx, |app, cx| {
            assert!(matches!(connection(app, cx), Some(Ok(Connection::OAuth(_)))));
        });
        fake.fail_revocations(false);

        view.update(cx, |app, cx| app.core.update(cx, |core, cx| core.disconnect_linear(cx)));
        eventually(cx, "disconnected", |cx| {
            view.read_with(cx, |app, cx| {
                matches!(connection(app, cx), Some(Ok(Connection::NotConnected)))
            })
        });
        assert_eq!(fake.revoked().len(), 1, "the refresh token was revoked");

        // Cancelled before the browser comes back: nothing is kept, and the
        // attempt holds until it has let go of the port. No key can be
        // saved meanwhile.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.linear_browser = Some(Arc::new(|_| {}));
                core.connect_linear(cx);
                core.save_linear_key("lin_api_ok".into(), cx);
                assert!(!core.linear_settings.busy, "no key save while connecting");
                core.cancel_linear_connect(cx);
                assert!(core.linear_settings.cancelling());
            });
        });
        eventually(cx, "cancelled attempt ended", |cx| {
            view.read_with(cx, |app, cx| app.core.read(cx).linear_settings.connecting.is_none())
        });
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(matches!(connection(app, cx), Some(Ok(Connection::NotConnected))));
            assert_eq!(core.linear_settings.error, None, "cancelling says nothing");
        });

        // A key Linear refuses is not kept; one it accepts is.
        fake.accept_api_key("lin_api_ok");
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| core.save_linear_key("lin_api_bad".into(), cx))
        });
        eventually(cx, "bad key refused", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).linear_settings.error.as_deref()
                    == Some("Linear did not accept that key.")
            })
        });
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| core.save_linear_key(" lin_api_ok ".into(), cx))
        });
        eventually(cx, "key kept", |cx| {
            view.read_with(cx, |app, cx| {
                matches!(connection(app, cx), Some(Ok(Connection::ApiKey(Some(_)))))
            })
        });
    }

    #[gpui_kit::test]
    fn settings_linear_additional_instructions_save_on_blur_and_close(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        view.update_in(cx, |app, window, cx| {
            app.run_command("open-settings", window, cx);
        });
        let input = view.read_with(cx, |app, _| {
            app.pickup_instructions_inputs.linear.clone().expect("linear instructions textarea")
        });

        let paths = view.read_with(cx, |app, cx| app.core.read(cx).paths.clone());

        // Typing alone does not commit half-written instructions to config.
        input.update_in(cx, |state, window, cx| {
            state.set_value("Deploy", window, cx);
            cx.emit(InputEvent::Change);
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            assert_eq!(app.core.read(cx).config.linear_auto_pickup_instructions, None);
        });

        // Blurring commits the finished instructions to config.json.
        input.update_in(cx, |state, window, cx| {
            state.set_value("  Run tempest review.\nOpen a draft PR.  ", window, cx);
            cx.emit(InputEvent::Blur);
        });
        eventually(cx, "global linear instructions saved on blur", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).config.linear_auto_pickup_instructions.as_deref()
                    == Some("Run tempest review.\nOpen a draft PR.")
            }) && tempest_core::config::AppConfig::load(&paths)
                .linear_auto_pickup_instructions
                .as_deref()
                == Some("Run tempest review.\nOpen a draft PR.")
        });
        assert_eq!(
            input.read_with(cx, |state, _| state.value().to_string()),
            "  Run tempest review.\nOpen a draft PR.  "
        );

        // Editing without blur and closing Settings commits the update before closing.
        input.update_in(cx, |state, window, cx| {
            state.set_value("Deploy only after approval.", window, cx);
            cx.emit(InputEvent::Change);
        });
        view.update(cx, |app, cx| app.close_settings(cx));
        eventually(cx, "global linear instructions saved on close", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).config.linear_auto_pickup_instructions.as_deref()
                    == Some("Deploy only after approval.")
            }) && tempest_core::config::AppConfig::load(&paths)
                .linear_auto_pickup_instructions
                .as_deref()
                == Some("Deploy only after approval.")
        });

        // Re-opening Settings syncs any config change made while Settings was closed.
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.config.linear_auto_pickup_instructions = Some("Updated externally.".into());
            });
            app.run_command("open-settings", window, cx);
        });
        assert_eq!(
            input.read_with(cx, |state, _| state.value().to_string()),
            "Updated externally."
        );

        // Clearing to whitespace and blurring removes the setting cleanly.
        input.update_in(cx, |state, window, cx| {
            state.set_value("   \n  ", window, cx);
            cx.emit(InputEvent::Blur);
        });
        eventually(cx, "cleared linear instructions removed from config.json", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).config.linear_auto_pickup_instructions.is_none()
            }) && tempest_core::config::AppConfig::load(&paths)
                .linear_auto_pickup_instructions
                .is_none()
        });
        let _ = scratch;
    }

    #[gpui_kit::test]
    fn closing_repo_settings_from_settings_does_not_focus_tab_behind_settings(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let file = std::path::Path::new(&scratch.worktree).join("notes.txt");
        std::fs::write(&file, "hello\n").unwrap();
        let file_str = file.to_string_lossy().into_owned();
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());

        // Open an editor tab in the workspace behind Settings.
        view.update_in(cx, |app, window, cx| {
            app.open_file(&file_str, None, None, window, cx);
        });
        eventually(cx, "editor opened and focused", |cx| {
            let has_editor = view.read_with(cx, |app, cx| !app.core.read(cx).editors.is_empty());
            let app_focus = view.read_with(cx, |app, _| app.focus.clone());
            has_editor
                && cx
                    .update(|window, cx| window.focused(cx).is_some_and(|focus| focus != app_focus))
        });
        let editor_focus =
            cx.update(|window, cx| window.focused(cx)).expect("editor starts focused");

        // Open Settings, then open Repository Settings over it and dismiss the dialog.
        view.update_in(cx, |app, window, cx| {
            app.run_command("open-settings", window, cx);
            app.open_repo_settings(repo, window, cx);
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();

        cx.update(|window, cx| {
            let app = view.read(cx);
            assert!(app.dialog.is_none(), "Repository Settings dismissed");
            assert!(app.settings_open, "Settings remains open");
            assert!(
                !editor_focus.is_focused(window),
                "underlying editor must not receive focus behind Settings"
            );
            assert!(app.focus.is_focused(window), "AppView holds focus so Escape still works");
        });

        // A second Escape closes Settings cleanly.
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            assert!(!app.settings_open, "Settings closed by Escape");
        });
    }

    #[gpui_kit::test]
    fn connect_via_claude_handles_errors_custom_server_and_disconnect(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let fail_next = Arc::new(AtomicBool::new(true));
        let fail_flag = fail_next.clone();
        let runner = Arc::new(tempest_linear::claude::ScriptedClaudeRunner::new(move |inv| {
            assert!(inv.stdin.contains("currently authenticated Linear user"));
            if fail_flag.load(Ordering::SeqCst) {
                Ok(tempest_linear::claude::ScriptedClaudeRunner::structured_ok(serde_json::json!({
                    "ok": false,
                    "error": "No Linear connector configured in Claude.",
                    "viewer": null
                })))
            } else {
                Ok(tempest_linear::claude::ScriptedClaudeRunner::structured_ok(serde_json::json!({
                    "ok": true,
                    "error": null,
                    "viewer": {
                        "id": "u-1",
                        "name": "Matt",
                        "email": "matt@example.com",
                        "organizationName": "Acme",
                        "urlKey": "acme"
                    }
                })))
            }
        }));
        let auth = Auth::new(
            Arc::new(MemoryStore::default()),
            tempest_linear::Endpoints::at("http://127.0.0.1:9"),
        );
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.trackers.linear = LinearIssueProvider::new(LinearClient::with_claude_runner(
                    auth,
                    runner.clone(),
                ));
                core.load_linear_connection(cx);
            });
        });
        eventually(cx, "starts disconnected", |cx| {
            view.read_with(cx, |app, cx| {
                matches!(connection(app, cx), Some(Ok(Connection::NotConnected)))
            })
        });

        // Invalid custom MCP server name fails immediately without invoking Claude.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.connect_linear_via_claude("bad server name!".into(), cx);
            });
        });
        view.read_with(cx, |app, cx| {
            let err = app.core.read(cx).linear_settings.error.as_deref().unwrap_or_default();
            assert!(err.contains("Invalid Claude MCP server name"), "{err}");
        });
        assert!(runner.invocations().is_empty());

        // Connector failure surfaces error and stays disconnected.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.connect_linear_via_claude(String::new(), cx);
            });
        });
        eventually(cx, "claude connector error shown", |cx| {
            view.read_with(cx, |app, cx| {
                let s = &app.core.read(cx).linear_settings;
                !s.busy
                    && s.error
                        .as_deref()
                        .is_some_and(|e| e.contains("No Linear connector configured"))
            })
        });
        view.read_with(cx, |app, cx| {
            assert!(matches!(connection(app, cx), Some(Ok(Connection::NotConnected))));
        });

        // Connecting with a custom MCP server rule normalizes, saves, and shows Connected via Claude.
        fail_next.store(false, Ordering::SeqCst);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.connect_linear_via_claude("mcp__work-linear__*".into(), cx);
            });
        });
        eventually(cx, "connected via claude", |cx| {
            view.read_with(cx, |app, cx| {
                let s = &app.core.read(cx).linear_settings;
                !s.busy
                    && matches!(
                        &s.connection,
                        Some(Ok(Connection::Claude(Some(account))))
                            if account.name == "Matt" && account.organization == "Acme"
                    )
                    && s.claude_mcp_server.as_deref() == Some("work-linear")
                    && s.has_write_scope
            })
        });
        let words =
            view.read_with(cx, |app, cx| account_words(&connection(app, cx).unwrap().unwrap()).1);
        assert_eq!(words, "Connected as Matt in Acme, via Claude.");
        let last_inv = runner.invocations().pop().expect("claude invocation recorded");
        let idx = last_inv.command.iter().position(|a| a == "--allowedTools").unwrap();
        assert!(last_inv.command[idx + 1].contains("mcp__work-linear__*"));

        // Opening Settings prefills the saved custom Claude MCP server input.
        view.update_in(cx, |app, window, cx| {
            app.run_command("open-settings", window, cx);
        });
        eventually(cx, "settings prefills custom claude mcp server", |cx| {
            view.read_with(cx, |app, cx| {
                app.linear_claude_server_input
                    .as_ref()
                    .is_some_and(|input| input.read(cx).value().as_ref() == "work-linear")
            })
        });

        // Disconnecting clears Claude mode cleanly.
        view.update(cx, |app, cx| app.core.update(cx, |core, cx| core.disconnect_linear(cx)));
        eventually(cx, "disconnected from claude mode", |cx| {
            view.read_with(cx, |app, cx| {
                matches!(connection(app, cx), Some(Ok(Connection::NotConnected)))
                    && app.core.read(cx).linear_settings.claude_mcp_server.is_none()
            })
        });
    }
}
