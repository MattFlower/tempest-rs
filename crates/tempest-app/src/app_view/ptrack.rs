//! Settings → ptrack: connecting Tempest to a ptrack server with its address
//! and an API key, seeing who it is connected as, and disconnecting. The
//! automatic pickup half of the page is Settings → Linear's, and added there.

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::setting::{SettingGroup, SettingItem, SettingPage};
use gpui_kit::component::{Disableable, Icon, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Context, Entity, Focusable, SharedString, Task, WeakEntity, Window, div, px,
};
use tempest_linear::Connection;
use tempest_linear::{READ_PERMISSION, WRITE_PERMISSION, mcp_url};

use super::AppView;
use super::core::AppCore;
use crate::theme;

/// What Settings → ptrack shows.
#[derive(Default)]
pub(super) struct PtrackSettings {
    /// How Tempest is connected; `None` until looked at.
    pub connection: Option<Result<Connection, String>>,
    /// The server it is connected to.
    pub address: Option<String>,
    /// Whether the key may change issues.
    pub can_write: bool,
    /// What is under way.
    pub busy: Option<&'static str>,
    /// Why the last attempt failed.
    pub error: Option<String>,
    /// Goes up when a step starts and when it ends, so that a look at the
    /// connection begun before then is known to be out of date.
    round: u64,
}

/// Where a server's address and an API key for it are typed.
#[derive(Clone)]
pub(super) struct PtrackInputs {
    pub address: Entity<InputState>,
    pub key: Entity<InputState>,
    /// The address Tempest last filled in. Another one there was typed.
    filled: String,
}

impl PtrackInputs {
    pub fn new(window: &mut Window, cx: &mut Context<AppView>) -> Self {
        Self {
            address: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("Server address, e.g. http://localhost:7878")
            }),
            key: cx.new(|cx| InputState::new(window, cx).placeholder("ptk_…").masked(true)),
            filled: String::new(),
        }
    }
}

/// The kept connection, as the page shows it. Reads the Keychain.
fn look(auth: &tempest_linear::Auth) -> PtrackSettings {
    let read = || -> tempest_linear::Result<PtrackSettings> {
        Ok(PtrackSettings {
            connection: Some(Ok(auth.connection()?)),
            address: auth.server_address()?,
            can_write: auth.has_write_scope()?,
            ..Default::default()
        })
    };
    read().unwrap_or_else(|error| PtrackSettings {
        connection: Some(Err(error.to_string())),
        ..Default::default()
    })
}

impl AppCore {
    /// Run one step off this thread and show how it left the connection.
    /// Answers whether it worked; one step at a time.
    fn change_ptrack_connection(
        &mut self,
        busy: &'static str,
        step: impl FnOnce(&tempest_linear::LinearClient) -> tempest_linear::Result<()> + Send + 'static,
        cx: &mut Context<Self>,
    ) -> Task<bool> {
        if self.ptrack_settings.busy.is_some() {
            return Task::ready(false);
        }
        self.ptrack_settings.busy = Some(busy);
        self.ptrack_settings.error = None;
        self.ptrack_settings.round += 1;
        cx.notify();
        let client = self.trackers.ptrack.client().clone();
        cx.spawn(async move |this, cx| {
            let (outcome, seen) = cx
                .background_executor()
                .spawn(async move { (step(&client), look(client.auth())) })
                .await;
            let worked = outcome.is_ok();
            let _ = this.update(cx, |this, cx| {
                this.ptrack_settings = PtrackSettings {
                    error: outcome.err().map(|error| error.to_string()),
                    round: this.ptrack_settings.round + 1,
                    ..seen
                };
                if worked {
                    this.linear_auto.teams.ptrack = None;
                }
                cx.notify();
            });
            worked
        })
    }

    /// Show what a look begun in `round` found. A step under way, or ended
    /// since, says how it left the connection itself.
    fn show_ptrack_look(&mut self, round: u64, seen: PtrackSettings, cx: &mut Context<Self>) {
        if self.ptrack_settings.busy.is_none() && self.ptrack_settings.round == round {
            self.ptrack_settings = PtrackSettings { round, ..seen };
            cx.notify();
        }
    }

    /// Check a server's address and a key for it, then keep them.
    fn connect_ptrack(
        &mut self,
        address: String,
        key: String,
        cx: &mut Context<Self>,
    ) -> Task<bool> {
        if key.trim().is_empty() {
            self.ptrack_settings.error = Some("Enter an API key from ptrack.".into());
            cx.notify();
            return Task::ready(false);
        }
        self.change_ptrack_connection(
            "Checking the server and key…",
            move |client| client.connect_ptrack(&address, &key).map(|_| ()),
            cx,
        )
    }

    /// Forget the kept address and key.
    fn disconnect_ptrack(&mut self, cx: &mut Context<Self>) {
        self.change_ptrack_connection("Disconnecting…", |client| client.auth().disconnect(), cx)
            .detach();
    }
}

impl AppView {
    fn connect_ptrack(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(inputs) = self.ptrack_inputs.clone() else {
            return;
        };
        let address = inputs.address.read(cx).value().to_string();
        let key = inputs.key.read(cx).value().to_string();
        let connected =
            self.core.update(cx, |core, cx| core.connect_ptrack(address.clone(), key, cx));
        cx.spawn_in(window, async move |this, cx| {
            // A key that was not kept stays, to try again: ptrack shows it once.
            if connected.await {
                let _ = this.update_in(cx, |this, window, cx| {
                    inputs.key.update(cx, |input, cx| input.set_value("", window, cx));
                    if let Some(inputs) = &mut this.ptrack_inputs {
                        inputs.filled = address;
                    }
                    this.show_ptrack_address(window, cx);
                });
            }
        })
        .detach();
    }

    /// Fill in the address of the server Tempest is connected to, unless
    /// another was typed or a key was: a key is for the address beside it, and
    /// must not end up beside another server's.
    fn show_ptrack_address(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(inputs) = &mut self.ptrack_inputs
            && let Some(address) = self.core.read(cx).ptrack_settings.address.clone()
            && !inputs.address.read(cx).focus_handle(cx).is_focused(window)
            && inputs.address.read(cx).value().as_ref() == inputs.filled
            && inputs.key.read(cx).value().is_empty()
        {
            inputs.filled = address.clone();
            inputs.address.update(cx, |input, cx| input.set_value(address, window, cx));
        }
    }

    /// Look at the kept connection again, each time Settings opens.
    pub(super) fn load_ptrack_connection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let core = self.core.read(cx);
        let auth = core.trackers.ptrack.client().auth().clone();
        let round = core.ptrack_settings.round;
        cx.spawn_in(window, async move |this, cx| {
            let loaded = cx.background_executor().spawn(async move { look(&auth) }).await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.core.update(cx, |core, cx| core.show_ptrack_look(round, loaded, cx));
                this.show_ptrack_address(window, cx);
            });
        })
        .detach();
    }
}

pub(super) fn ptrack_page(view: &WeakEntity<AppView>) -> SettingPage {
    let (account_view, server_view) = (view.clone(), view.clone());
    SettingPage::new("ptrack")
        .icon(Icon::new(IconName::CircleDot))
        .description(
            "Lets New Worktree start a worktree from an issue in ptrack, a self-hosted issue tracker (From ptrack), updates issue statuses when creating or archiving worktrees, and continually picks up available tickets per repository.",
        )
        .group(
            SettingGroup::new().title("Account").item(
                SettingItem::render(move |_, _, cx| account_field(&account_view, cx))
                    .keywords(["ptrack", "connect", "account", "disconnect", "mcp"]),
            ),
        )
        .group(
            SettingGroup::new()
                .title("Server and API key")
                .description(format!(
                    "In ptrack, click your name to make an API key with the permissions \"{READ_PERMISSION}\" and \"{WRITE_PERMISSION}\". A key limited to some teams works for those teams. It is kept in your Keychain, and no agent is given it.",
                ))
                .item(
                    SettingItem::render(move |_, _, cx| server_field(&server_view, cx))
                        .keywords(["ptrack", "server", "address", "url", "api key", "token"]),
                ),
        )
}

fn note(text: impl Into<SharedString>) -> gpui_kit::Div {
    div().text_size(px(12.)).text_color(theme::overlay()).child(text.into())
}

fn account_words(connection: &Connection, address: &str) -> String {
    match connection {
        Connection::NotConnected => "Not connected.".into(),
        Connection::Environment => {
            format!("Using PTRACK_API_KEY from the environment Tempest started in, on {address}.")
        }
        Connection::ApiKey(Some(account)) => format!("Connected as {} on {address}.", account.name),
        _ => format!("Connected to {address}."),
    }
}

fn account_field(view: &WeakEntity<AppView>, cx: &App) -> AnyElement {
    let Some(app) = view.upgrade() else {
        return div().into_any_element();
    };
    let core_entity = app.read(cx).core.clone();
    let state = &core_entity.read(cx).ptrack_settings;
    let address = state.address.as_deref().unwrap_or_default();
    let mut body = div().w_full().flex().flex_col().gap_2();
    match &state.connection {
        None => body = body.child(note("Looking…")),
        Some(Err(error)) => {
            body =
                body.child(div().text_size(px(12.)).text_color(theme::red()).child(error.clone()))
        }
        Some(Ok(connection)) => {
            let connected = *connection != Connection::NotConnected;
            let color = if connected { theme::green() } else { theme::overlay() };
            let disconnect = core_entity.clone();
            body = body.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().size(px(7.)).flex_none().rounded_full().bg(color))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(12.))
                            .debug_selector(|| "ptrack-connection".to_owned())
                            .child(account_words(connection, address)),
                    )
                    .when(matches!(connection, Connection::ApiKey(_)), |row| {
                        row.child(
                            Button::new("ptrack-disconnect")
                                .debug_selector(|| "ptrack-disconnect".to_owned())
                                .outline()
                                .xsmall()
                                .disabled(state.busy.is_some())
                                .label("Disconnect")
                                .on_click(move |_, _, cx| {
                                    disconnect.update(cx, |core, cx| core.disconnect_ptrack(cx));
                                }),
                        )
                    }),
            );
            if connected && !state.can_write {
                body = body.child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme::yellow())
                        .debug_selector(|| "ptrack-read-only".to_owned())
                        .child(format!(
                            "This key is read-only. Connect with one that has the permission \"{WRITE_PERMISSION}\" to let Tempest update issue statuses and pick up tickets.",
                        )),
                );
            }
            if connected {
                body = body.child(note(format!(
                    "Agents can use ptrack themselves through its own MCP server at {}, with a key you give them.",
                    mcp_url(address)
                )));
            }
        }
    }
    body.children(state.busy.map(note))
        .children(
            state
                .error
                .clone()
                .map(|error| div().text_size(px(12.)).text_color(theme::red()).child(error)),
        )
        .into_any_element()
}

fn server_field(view: &WeakEntity<AppView>, cx: &App) -> AnyElement {
    let Some(app) = view.upgrade() else {
        return div().into_any_element();
    };
    let Some(inputs) = app.read(cx).ptrack_inputs.clone() else {
        return div().into_any_element();
    };
    let busy = app.read(cx).core.read(cx).ptrack_settings.busy.is_some();
    let connect = view.clone();
    let field = |input: &Entity<InputState>| {
        div()
            .flex_1()
            .rounded_md()
            .border_1()
            .border_color(theme::surface1())
            .child(Input::new(input).appearance(false))
    };
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap_2()
        .child(div().flex().child(field(&inputs.address)))
        .child(
            div().flex().items_center().gap_2().child(field(&inputs.key)).child(
                Button::new("ptrack-connect")
                    .debug_selector(|| "ptrack-connect".to_owned())
                    .primary()
                    .xsmall()
                    .disabled(busy)
                    .label("Connect")
                    .on_click(move |_, window, cx| {
                        let _ = connect.update(cx, |this, cx| this.connect_ptrack(window, cx));
                    }),
            ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gpui_kit::{Modifiers, TestAppContext, VisualTestContext};
    use tempest_core::config::{IssueTracker, LinearRepoConfig, RepoSettings};
    use tempest_linear::fake::{FakeLinear, comment_json, issue_json, ptrack_issue_json};
    use tempest_linear::{
        Auth, Credentials, LinearClient, LinearIssueProvider, MemoryStore, Saved,
    };

    use super::*;
    use crate::app_view::dialogs::{Dialog, DialogState, NewWorktreeMode, in_another_tab};
    use crate::app_view::test_support::{app_on_repo, app_on_repo_in_root, eventually};
    use crate::app_view::{SourceRepo, Worktree};

    fn provider(auth: Auth) -> LinearIssueProvider {
        LinearIssueProvider::new(LinearClient::new(auth))
    }

    /// Both trackers connected, each with a `TEM-9` of its own.
    fn connect_both(
        view: &Entity<AppView>,
        cx: &mut VisualTestContext,
    ) -> (FakeLinear, FakeLinear, SourceRepo) {
        let (linear, ptrack) = (FakeLinear::start(), FakeLinear::start_ptrack());
        linear.accept_api_key("lin_api_ok");
        linear.add_issue(issue_json("TEM-9", "In Linear", "From Linear", "me/linear-tem-9"));
        ptrack.accept_ptrack_key("ptk_ok", &["read", "issues:create"]);
        ptrack.add_issue(ptrack_issue_json("TEM-9", "In ptrack", "From ptrack", "me/ptrack-tem-9"));
        let kept = |credentials| Arc::new(MemoryStore::with(Saved { credentials, account: None }));
        let linear_auth = Auth::new(
            kept(Credentials::ApiKey { key: "lin_api_ok".into() }),
            linear.endpoints.clone(),
        );
        let ptrack_auth = Auth::ptrack(kept(Credentials::Ptrack {
            address: ptrack.address(),
            key: "ptk_ok".into(),
            can_write: true,
        }));
        let repo = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.trackers.linear = provider(linear_auth);
                core.trackers.ptrack = provider(ptrack_auth);
                core.repos[0].clone()
            })
        });
        (linear, ptrack, repo)
    }

    /// The worktree made from an issue in `tracker`, once pickup has settled.
    fn worktree_of(
        app: &AppView,
        repo: &SourceRepo,
        tracker: IssueTracker,
        id: &str,
        cx: &App,
    ) -> Option<Worktree> {
        let core = app.core.read(cx);
        if core.linear_auto.in_flight_repos.contains(&repo.path) {
            return None;
        }
        core.worktrees[&repo.id]
            .iter()
            .find(|worktree| {
                core.issue_links.get(&worktree.path).is_some_and(|link| {
                    link.source.tracker() == Some(tracker) && link.identifier.as_deref() == Some(id)
                })
            })
            .cloned()
    }

    fn click(selector: &'static str, cx: &mut VisualTestContext) {
        let at =
            cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is drawn")).center();
        cx.simulate_click(at, Modifiers::default());
        cx.run_until_parked();
    }

    #[gpui_kit::test]
    fn connect_to_a_server_see_who_as_and_disconnect(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let fake = FakeLinear::start_ptrack();
        fake.accept_ptrack_key("ptk_full", &["read", "issues:create"]);
        fake.accept_ptrack_key("ptk_read", &["read"]);
        let address = fake.address();
        view.update_in(cx, |app, window, cx| app.run_command("open-settings", window, cx));
        eventually(cx, "not connected yet", |cx| {
            view.read_with(cx, |app, cx| {
                matches!(
                    app.core.read(cx).ptrack_settings.connection,
                    Some(Ok(Connection::NotConnected))
                )
            })
        });
        let inputs = view.read_with(cx, |app, _| app.ptrack_inputs.clone().unwrap());
        let connect = |server: &str, key: &str, cx: &mut VisualTestContext| {
            view.update_in(cx, |app, window, cx| {
                inputs.address.update(cx, |input, cx| input.set_value(server, window, cx));
                inputs.key.update(cx, |input, cx| input.set_value(key, window, cx));
                app.connect_ptrack(window, cx);
            });
            eventually(cx, "the attempt ended", |cx| {
                view.read_with(cx, |app, cx| app.core.read(cx).ptrack_settings.busy.is_none())
            });
            cx.run_until_parked();
            view.read_with(cx, |app, cx| app.core.read(cx).ptrack_settings.error.clone())
        };

        // Refused, the key stays to try again: ptrack shows it only once.
        assert_eq!(connect(&address, " ", cx).unwrap(), "Enter an API key from ptrack.");
        assert!(connect("localhost", "ptk_full", cx).unwrap().contains("http"));
        assert_eq!(connect(&address, "ptk_bad", cx).unwrap(), "ptrack did not accept that key.");
        assert_eq!(inputs.key.read_with(cx, |input, _| input.value().to_string()), "ptk_bad");

        // The server is what tells two connections apart.
        assert_eq!(connect(&format!(" {address}/ "), "ptk_full", cx), None);
        view.read_with(cx, |app, cx| {
            assert_eq!(inputs.key.read(cx).value().as_ref(), "");
            assert_eq!(inputs.address.read(cx).value().as_ref(), address);
            let state = &app.core.read(cx).ptrack_settings;
            let connection = state.connection.clone().unwrap().unwrap();
            let words = account_words(&connection, state.address.as_deref().unwrap());
            assert_eq!(words, format!("Connected as Matt on {address}."));
            assert!(state.can_write);
        });
        assert_eq!(connect(&address, "ptk_read", cx), None);
        view.read_with(cx, |app, cx| assert!(!app.core.read(cx).ptrack_settings.can_write));

        // A key that was not kept stays with the address it was typed for, also
        // when Settings opens again and finds the other server connected.
        let fields = |cx: &mut VisualTestContext| {
            inputs.address.read_with(cx, |address, cx| {
                (address.value().to_string(), inputs.key.read(cx).value().to_string())
            })
        };
        let look_again = |cx: &mut VisualTestContext| {
            view.update_in(cx, |app, window, cx| app.load_ptrack_connection(window, cx));
            cx.run_until_parked();
        };
        let other = "http://127.0.0.1:9";
        assert!(connect(other, "ptk_other", cx).unwrap().contains("Could not reach"));
        look_again(cx);
        assert_eq!(fields(cx), (other.to_owned(), "ptk_other".to_owned()));
        view.read_with(cx, |app, cx| {
            let state = &app.core.read(cx).ptrack_settings;
            assert_eq!(state.address.as_deref(), Some(address.as_str()), "still connected");
        });
        // Nor does a look that ends between typing the two change the address.
        view.update_in(cx, |_, window, cx| {
            inputs.key.update(cx, |input, cx| input.set_value("", window, cx));
        });
        look_again(cx);
        assert_eq!(fields(cx), (other.to_owned(), String::new()));

        // What a look found before disconnecting is not shown after it.
        let (round, seen) = view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                let seen = look(core.trackers.ptrack.client().auth());
                let round = core.ptrack_settings.round;
                core.disconnect_ptrack(cx);
                // Nor does a look begun during a step let another one start.
                let during = look(core.trackers.ptrack.client().auth());
                core.show_ptrack_look(core.ptrack_settings.round, during, cx);
                assert_eq!(core.ptrack_settings.busy, Some("Disconnecting…"));
                (round, seen)
            })
        });
        assert_eq!(seen.address.as_deref(), Some(address.as_str()));
        let disconnected = |cx: &mut VisualTestContext| {
            view.read_with(cx, |app, cx| {
                let state = &app.core.read(cx).ptrack_settings;
                state.address.is_none()
                    && matches!(state.connection, Some(Ok(Connection::NotConnected)))
            })
        };
        eventually(cx, "disconnected", disconnected);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| core.show_ptrack_look(round, seen, cx));
        });
        assert!(disconnected(cx));
    }

    #[gpui_kit::test]
    fn a_worktree_can_be_made_from_either_tracker_in_any_repository(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        let (linear, ptrack, repo) = connect_both(&view, cx);
        let submit = |mode, text: &str, cx: &mut VisualTestContext| {
            view.update_in(cx, |app, window, cx| {
                app.open_new_worktree(&repo.id, window, cx);
                app.set_new_worktree_mode(mode, window, cx);
                let Some(DialogState { dialog: Dialog::New { from, .. }, .. }) = &mut app.dialog
                else {
                    panic!("New Worktree expected");
                };
                from.start_agent = false;
                from.source_ref.update(cx, |input, cx| input.set_value(text, window, cx));
                app.submit_dialog(window, cx);
                app.dialog.as_ref().and_then(|state| state.error.clone())
            })
        };
        let (in_linear, in_ptrack) = (
            NewWorktreeMode::Tracker(IssueTracker::Linear),
            NewWorktreeMode::Tracker(IssueTracker::Ptrack),
        );
        let address = ptrack.address();
        for (mode, text, tab) in [
            (in_ptrack, "linear:TEM-9".to_owned(), "a Linear issue — switch to From Linear."),
            (in_linear, "ptrack:TEM-9".to_owned(), "a ptrack issue — switch to From ptrack."),
            (
                in_linear,
                format!("{address}/issue/TEM-9"),
                "a ptrack issue — switch to From ptrack.",
            ),
            (in_ptrack, "#42".to_owned(), "a GitHub issue — switch to From Issue."),
        ] {
            assert_eq!(submit(mode, &text, cx), Some(format!("That looks like {tab}")), "{text}");
        }

        // From Issue is GitHub's. It names the tab of the repository's tracker:
        // Linear with both connected and none chosen, or the only one there is.
        let pointed_to = |tracker: IssueTracker, cx: &mut VisualTestContext| {
            assert_eq!(submit(NewWorktreeMode::Issue, "TEM-9", cx), None);
            let expected = in_another_tab(Some(tracker));
            eventually(cx, "pointed to the tracker's tab", |cx| {
                view.read_with(cx, |app, _| {
                    let state = app.dialog.as_ref().unwrap();
                    !state.busy && state.error.as_deref() == Some(expected.as_str())
                })
            });
        };
        pointed_to(IssueTracker::Linear, cx);
        // It is about what was typed, not about what replaced it since.
        assert_eq!(submit(NewWorktreeMode::Issue, "TEM-9", cx), None);
        view.update_in(cx, |app, window, cx| {
            let state = app.dialog.as_ref().unwrap();
            assert!(state.busy);
            let Dialog::New { from, .. } = &state.dialog else {
                panic!("New Worktree expected");
            };
            from.source_ref.clone().update(cx, |input, cx| input.set_value("42", window, cx));
        });
        eventually(cx, "ready for another try", |cx| {
            view.read_with(cx, |app, _| !app.dialog.as_ref().unwrap().busy)
        });
        view.read_with(cx, |app, _| assert_eq!(app.dialog.as_ref().unwrap().error, None));
        let both = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                let both = core.trackers.clone();
                let nowhere = tempest_linear::Endpoints::at("http://127.0.0.1:9");
                let nothing = Arc::new(MemoryStore::default());
                core.trackers.linear = provider(Auth::new(nothing, nowhere));
                both
            })
        });
        pointed_to(IssueTracker::Ptrack, cx);
        view.update(cx, |app, cx| app.core.update(cx, |core, _| core.trackers = both));

        // An ID alone is in the tab's own tracker, and only that one is told.
        assert_eq!(submit(in_ptrack, "TEM-9", cx), None);
        eventually(cx, "a worktree from ptrack's TEM-9", |cx| {
            view.read_with(cx, |app, cx| {
                worktree_of(app, &repo, IssueTracker::Ptrack, "TEM-9", cx).is_some()
            })
        });
        assert_eq!(ptrack.issue_state("TEM-9").as_deref(), Some("In Progress"));
        assert_eq!(linear.issue_state("TEM-9").as_deref(), Some("Todo"));
        view.read_with(cx, |app, cx| {
            let made = worktree_of(app, &repo, IssueTracker::Ptrack, "TEM-9", cx).unwrap();
            let link = &app.core.read(cx).issue_links[&made.path];
            assert_eq!(link.url, format!("{address}/issue/TEM-9"));
        });
        assert_eq!(submit(in_linear, "TEM-9", cx), None);
        eventually(cx, "a worktree from Linear's TEM-9", |cx| {
            view.read_with(cx, |app, cx| {
                worktree_of(app, &repo, IssueTracker::Linear, "TEM-9", cx).is_some()
            })
        });
        assert_eq!(linear.issue_state("TEM-9").as_deref(), Some("In Progress"));
    }

    /// From a repository set up before ptrack was there: it stays on Linear
    /// until another tracker is chosen, then takes tickets from that one only,
    /// while those it already has stay in the one they came from.
    #[gpui_kit::test]
    fn a_repository_picks_up_from_the_one_tracker_it_chose(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo_in_root(cx);
        let (linear, ptrack, repo) = connect_both(&view, cx);
        let on_disk = || {
            let text = std::fs::read_to_string(scratch.config.join("repo-settings.json")).unwrap();
            serde_json::from_str::<serde_json::Value>(&text).unwrap()[&repo.path].clone()
        };
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                let settings = RepoSettings {
                    linear: Some(LinearRepoConfig {
                        auto_pickup: Some(true),
                        team_key: Some("TEM".into()),
                        max_concurrent: Some(3),
                        ..Default::default()
                    }),
                    ..Default::default()
                };
                let manager = core.manager.clone().unwrap();
                manager.lock().save_repo_settings(&repo.path, &settings).unwrap();
                core.repo_settings.insert(repo.path.clone(), settings);
                core.trigger_linear_pickup_for_repo(&repo.path, true, cx);
            });
        });
        eventually(cx, "TEM-9 picked up from Linear", |cx| {
            view.read_with(cx, |app, cx| {
                worktree_of(app, &repo, IssueTracker::Linear, "TEM-9", cx).is_some()
            })
        });
        assert!(on_disk().get("issueTracker").is_none(), "nothing written until chosen");
        assert_eq!(ptrack.issue_state("TEM-9").as_deref(), Some("Todo"));

        // Choose ptrack in Repository Settings: nothing of Linear's comes along.
        linear.add_issue(issue_json("TEM-10", "Later", "Not taken", "me/tem-10"));
        ptrack.add_issue(ptrack_issue_json("PT-1", "Another team", "Take it", "me/pt-1"));
        view.update_in(cx, |app, window, cx| {
            app.open_repo_settings_tracker(repo.clone(), window, cx)
        });
        cx.run_until_parked();
        // It opens at its end, so scroll the choice into view.
        let at = cx.debug_bounds("repo-tracker-ptrack").expect("a choice of tracker").center();
        view.update(cx, |app, cx| {
            let Some(DialogState { dialog: Dialog::RepoSettings { scroll, .. }, .. }) = &app.dialog
            else {
                panic!("Repository Settings expected");
            };
            scroll.set_offset(scroll.offset() + gpui_kit::point(px(0.), px(300.) - at.y));
            cx.notify();
        });
        cx.run_until_parked();
        click("repo-tracker-ptrack", cx);
        view.update_in(cx, |app, window, cx| {
            let Some(DialogState {
                dialog: Dialog::RepoSettings { draft, tracker, tracker_inputs, .. },
                ..
            }) = &mut app.dialog
            else {
                panic!("Repository Settings expected");
            };
            assert_eq!(*tracker, IssueTracker::Ptrack);
            assert_eq!(tracker_inputs.ptrack.team_key.read(cx).value().as_ref(), "");
            assert_eq!(tracker_inputs.linear.team_key.read(cx).value().as_ref(), "TEM");
            draft.ptrack = Some(LinearRepoConfig {
                auto_pickup: Some(true),
                max_concurrent: Some(3),
                request_pr: Some(true),
                ..Default::default()
            });
            app.submit_dialog(window, cx);
        });
        eventually(cx, "PT-1 picked up from ptrack", |cx| {
            view.read_with(cx, |app, cx| {
                worktree_of(app, &repo, IssueTracker::Ptrack, "PT-1", cx).is_some()
            })
        });
        let saved = on_disk();
        assert_eq!(saved["issueTracker"], "ptrack");
        assert_eq!(saved["ptrack"]["autoPickup"], true);
        assert_eq!(saved["linear"]["autoPickup"], false, "on in one tracker only");
        assert_eq!(saved["linear"]["teamKey"], "TEM", "and kept for going back");
        assert_eq!(linear.issue_state("TEM-10").as_deref(), Some("Todo"));
        // Work on a TEM-9 is under way here, so another one waits.
        assert_eq!(ptrack.issue_state("TEM-9").as_deref(), Some("Todo"));
        let from_linear = view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert_eq!(core.active_ticket_identifiers(&repo.id).len(), 2, "both use up a slot");
            let made = worktree_of(app, &repo, IssueTracker::Ptrack, "PT-1", cx).unwrap();
            let prompt = core.first_prompts.iter().find(|((path, _), _)| *path == made.path);
            let prompt = prompt.expect("the agent's prompt").1;
            assert!(prompt.contains("ptrack issue PT-1"), "{prompt}");
            assert!(prompt.contains("ptrack: PT-1") && !prompt.contains("Closes PT-1"), "{prompt}");
            worktree_of(app, &repo, IssueTracker::Linear, "TEM-9", cx).unwrap()
        });

        // The one from Linear is done there. That frees ptrack's own TEM-9.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.archive_worktree_now(
                    from_linear,
                    None,
                    tempest_core::worktree::UnsavedWork::Keep,
                    cx,
                )
            });
        });
        eventually(cx, "ptrack's TEM-9 picked up", |cx| {
            view.read_with(cx, |app, cx| {
                worktree_of(app, &repo, IssueTracker::Ptrack, "TEM-9", cx).is_some()
            })
        });
        assert_eq!(linear.issue_state("TEM-9").as_deref(), Some("Done"));
        assert_eq!(ptrack.issue_state("TEM-9").as_deref(), Some("In Progress"));
        let from_ptrack = view.read_with(cx, |app, cx| {
            worktree_of(app, &repo, IssueTracker::Ptrack, "TEM-9", cx).unwrap()
        });

        // The sidebar's switch is for ptrack, and leaves Linear's settings be.
        view.update_in(cx, |app, window, cx| {
            app.toggle_repo_linear_auto_pickup(repo.clone(), window, cx)
        });
        eventually(cx, "turned off on disk", |cx| {
            let idle = view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                assert_eq!(core.repo_tracker(&repo.path), IssueTracker::Ptrack);
                core.linear_auto.saving_auto_pickup.is_empty()
                    && core.repo_settings[&repo.path].auto_pickup().is_none()
            });
            idle && on_disk()["ptrack"]["autoPickup"] == false
        });
        assert_eq!(on_disk()["linear"]["teamKey"], "TEM");

        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.archive_worktree_now(
                    from_ptrack,
                    None,
                    tempest_core::worktree::UnsavedWork::Keep,
                    cx,
                )
            });
        });
        eventually(cx, "ptrack's TEM-9 is done", |_| {
            ptrack.issue_state("TEM-9").as_deref() == Some("Done")
        });
        assert_eq!(linear.issue_state("TEM-10").as_deref(), Some("Todo"));
    }

    /// The agent can open what the ticket shows, whichever tracker it is from,
    /// and the user hears of what it cannot.
    /// Switched off, neither tracker's tickets are taken, not even by a check
    /// that has begun. Switched on again, they are at once, except from a
    /// tracker that is paused by itself.
    #[gpui_kit::test]
    fn pickup_switched_off_globally_takes_nothing_from_either_tracker(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo_in_root(cx);
        let (linear, ptrack, repo) = connect_both(&view, cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        let config_file = scratch.config.join("config.json");
        let on_disk = || {
            let text = std::fs::read_to_string(&config_file).unwrap_or_default();
            serde_json::from_str::<serde_json::Value>(&text).unwrap_or_default()
        };
        let toggle = |cx: &mut VisualTestContext| {
            view.update_in(cx, |app, window, cx| {
                app.run_command("ticket-pickup.toggle", window, cx)
            });
        };
        let pick_up_from = |tracker, cx: &mut VisualTestContext| {
            core.update(cx, |core, _| {
                let mut settings =
                    RepoSettings { issue_tracker: Some(tracker), ..Default::default() };
                *settings.tracker_config_mut(tracker) =
                    Some(LinearRepoConfig { auto_pickup: Some(true), ..Default::default() });
                core.repo_settings.insert(repo.path.clone(), settings);
            });
        };
        let settled = |cx: &mut VisualTestContext| {
            eventually(cx, "the check is over", |cx| {
                core.read_with(cx, |core, _| core.linear_auto.in_flight_repos.is_empty())
            });
        };

        pick_up_from(IssueTracker::Ptrack, cx);
        core.update(cx, |core, cx| {
            core.trigger_linear_pickup_for_repo(&repo.path, true, cx);
            assert!(core.linear_auto.in_flight_repos.contains(&repo.path));
        });
        toggle(cx);
        settled(cx);
        for (tracker, server) in [(IssueTracker::Linear, &linear), (IssueTracker::Ptrack, &ptrack)]
        {
            pick_up_from(tracker, cx);
            core.update(cx, |core, cx| {
                assert!(core.auto_pickup_paused(tracker));
                core.linear_auto.last_poll.clear();
                core.trigger_linear_pickup_for_repo(&repo.path, true, cx);
                core.poll_linear_auto(cx);
                assert!(core.linear_auto.in_flight_repos.is_empty(), "{tracker} is not asked");
                // Nor does taking back a pause of its own change that.
                core.set_auto_pickup_paused(tracker, true, cx);
                core.set_auto_pickup_paused(tracker, false, cx);
                assert!(core.linear_auto.in_flight_repos.is_empty(), "{tracker} is not asked");
            });
            assert_eq!(server.issue_state("TEM-9").as_deref(), Some("Todo"));
        }
        eventually(cx, "the switch is kept", |_| on_disk()["autoPickupDisabled"] == true);

        // Linear stays paused by itself; the repository takes from ptrack.
        core.update(cx, |core, cx| core.set_auto_pickup_paused(IssueTracker::Linear, true, cx));
        toggle(cx);
        core.read_with(cx, |core, _| {
            assert!(core.auto_pickup_paused(IssueTracker::Linear));
            assert!(!core.auto_pickup_paused(IssueTracker::Ptrack));
        });
        eventually(cx, "TEM-9 picked up from ptrack", |cx| {
            view.read_with(cx, |app, cx| {
                worktree_of(app, &repo, IssueTracker::Ptrack, "TEM-9", cx).is_some()
            })
        });
        assert_eq!(linear.issue_state("TEM-9").as_deref(), Some("Todo"));
        eventually(cx, "the switch is kept", |_| on_disk().get("autoPickupDisabled").is_none());
    }

    /// Off when Tempest starts, pickup is checked at once when it is switched
    /// on, not at the next round.
    #[gpui_kit::test]
    fn pickup_kept_off_from_an_earlier_run_starts_when_switched_on(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        let (_linear, ptrack, repo) = connect_both(&view, cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        core.update(cx, |core, cx| {
            // As it is after the settings were read.
            core.config.auto_pickup_disabled = Some(true);
            core.sync_auto_pickup_pauses(cx);
            let settings = RepoSettings {
                issue_tracker: Some(IssueTracker::Ptrack),
                ptrack: Some(LinearRepoConfig { auto_pickup: Some(true), ..Default::default() }),
                ..Default::default()
            };
            core.repo_settings.insert(repo.path.clone(), settings);
            core.linear_auto.last_poll.insert(repo.path.clone(), std::time::Instant::now());
        });
        view.update(cx, |app, cx| app.set_auto_pickup_enabled(true, cx));
        eventually(cx, "TEM-9 picked up", |cx| {
            view.read_with(cx, |app, cx| {
                worktree_of(app, &repo, IssueTracker::Ptrack, "TEM-9", cx).is_some()
            })
        });
        assert_eq!(ptrack.issue_state("TEM-9").as_deref(), Some("In Progress"));
    }

    #[gpui_kit::test]
    fn a_ticket_picked_up_brings_its_images(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        let (linear, ptrack, repo) = connect_both(&view, cx);
        let png = b"\x89PNG\r\n\x1a\n";
        linear.add_file("/files/a/b", png);
        ptrack.add_file("/images/10cd", png);
        let in_linear = format!("![image.png]({}/a/b)", linear.endpoints.files);
        linear.add_issue(issue_json("LIN-1", "With an image", &in_linear, "me/lin-1"));
        ptrack.add_issue(ptrack_issue_json(
            "PTR-1",
            "With images",
            "![image.png](/images/10cd) ![gone](/images/20)",
            "me/ptr-1",
        ));
        for (tracker, team, address, notice) in [
            (IssueTracker::Linear, "LIN", format!("{}/a/b", linear.endpoints.files), None),
            (
                IssueTracker::Ptrack,
                "PTR",
                "/images/10cd".to_owned(),
                Some("The agent did not get 1 image of ptrack issue PTR-1: ptrack: HTTP 404"),
            ),
        ] {
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, cx| {
                    let config = Some(LinearRepoConfig {
                        auto_pickup: Some(true),
                        team_key: Some(team.into()),
                        max_concurrent: Some(3),
                        ..Default::default()
                    });
                    let mut settings =
                        RepoSettings { issue_tracker: Some(tracker), ..Default::default() };
                    match tracker {
                        IssueTracker::Linear => settings.linear = config,
                        IssueTracker::Ptrack => settings.ptrack = config,
                    }
                    let manager = core.manager.clone().unwrap();
                    manager.lock().save_repo_settings(&repo.path, &settings).unwrap();
                    core.repo_settings.insert(repo.path.clone(), settings);
                    core.trigger_linear_pickup_for_repo(&repo.path, true, cx);
                });
            });
            let id = format!("{team}-1");
            eventually(cx, "picked up", |cx| {
                view.read_with(cx, |app, cx| worktree_of(app, &repo, tracker, &id, cx).is_some())
            });
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                let made = worktree_of(app, &repo, tracker, &id, cx).unwrap();
                let image = format!("{}/.tempest/issue-images/image-1.png", made.path);
                assert_eq!(std::fs::read(&image).unwrap(), png);
                let prompt = core.first_prompts.iter().find(|((path, _), _)| *path == made.path);
                let prompt = prompt.expect("the agent's prompt").1;
                let line = format!("\n- @{image} (image.png, shown as {address})");
                assert!(prompt.contains(&line), "{prompt}");
                let told = core.notice.as_deref().unwrap_or_default();
                match notice {
                    Some(notice) => assert!(told.contains(notice), "{told}"),
                    None => assert!(!told.contains("did not get"), "{told}"),
                }
            });
        }
    }

    /// Tempest ended while it saved a ticket's images. The next one gets them
    /// again, from the tracker the ticket is in whichever the repository uses
    /// by then, or has the agent start without them.
    #[gpui_kit::test]
    fn a_ticket_left_while_its_images_were_saved_gets_them_again(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        let (_linear, ptrack, repo) = connect_both(&view, cx);
        let png = b"\x89PNG\r\n\x1a\n";
        ptrack.add_file("/images/10cd", png);
        let text = "![image.png](/images/10cd)";
        ptrack.add_issue(ptrack_issue_json("PTR-1", "With an image", text, "me/ptr-1"));
        let poll = |settings: RepoSettings, cx: &mut VisualTestContext| {
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, cx| {
                    core.first_prompts.clear();
                    core.linear_auto.recovered_on_startup.clear();
                    core.repo_settings.insert(repo.path.clone(), settings);
                    core.trigger_linear_pickup_for_repo(&repo.path, true, cx);
                });
            });
            eventually(cx, "the poll ends", |cx| {
                view.read_with(cx, |app, cx| {
                    !app.core.read(cx).linear_auto.in_flight_repos.contains(&repo.path)
                })
            });
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                let prompt = core.first_prompts.values().next().expect("the agent's prompt");
                (prompt.clone(), core.notice.as_deref().unwrap_or_default().to_owned())
            })
        };
        let pickup = |team: &str, prompt: &str| {
            Some(LinearRepoConfig {
                auto_pickup: Some(true),
                team_key: Some(team.into()),
                max_concurrent: Some(1),
                extra_prompt: Some(prompt.into()),
                ..Default::default()
            })
        };
        poll(
            RepoSettings {
                issue_tracker: Some(IssueTracker::Ptrack),
                ptrack: pickup("PTR", "For ptrack"),
                ..Default::default()
            },
            cx,
        );
        let (made, linked, paths) = view.read_with(cx, |app, cx| {
            let made = worktree_of(app, &repo, IssueTracker::Ptrack, "PTR-1", cx).unwrap();
            let core = app.core.read(cx);
            (made.path.clone(), core.issue_links[&made.path].clone(), core.paths.clone())
        });
        let file = paths.root().join("linear-pending-launches.json");
        assert!(!file.exists(), "its agent was started");

        let leave = |comments: usize| {
            let left = serde_json::json!({ &made: {
                "tracker": "ptrack", "repoId": repo.id, "repoPath": repo.path,
                "worktreePath": made, "issueLabel": "PTR-1", "issueTitle": "With an image",
                "agentKind": "claude", "prompt": "As it was on record", "comments": comments,
                "imagesOf": linked,
            }});
            std::fs::write(&file, left.to_string()).unwrap();
        };
        let in_linear_now = || RepoSettings {
            issue_tracker: Some(IssueTracker::Linear),
            linear: pickup("NONE", "For Linear"),
            ptrack: pickup("PTR", "For ptrack"),
            ..Default::default()
        };
        leave(0);
        let (prompt, told) = poll(in_linear_now(), cx);
        assert!(!file.exists());
        // What was saved before is not touched.
        let image = format!("{made}/.tempest/issue-images-2/image-1.png");
        assert_eq!(std::fs::read(&image).unwrap(), png);
        assert!(prompt.contains(&format!("\n- @{image} (image.png, ")), "{prompt}");
        assert!(prompt.ends_with("For ptrack"), "{prompt}");
        assert!(told.starts_with("Resumed agent for ptrack issue PTR-1 "), "{told}");
        assert!(!told.contains("did not get"), "{told}");

        // The prompt on record has all the comments, and is not given up for
        // one that would lack some. Without any there is nothing to lack.
        ptrack.set_comments_error(Some("busy"));
        leave(0);
        let (prompt, _) = poll(in_linear_now(), cx);
        assert!(prompt.contains("/issue-images-3/image-1.png (image.png, "), "{prompt}");
        leave(1);
        let (prompt, told) = poll(in_linear_now(), cx);
        assert!(!file.exists());
        assert_eq!(prompt, "As it was on record");
        let expected = "The agent did not get the images of ptrack issue PTR-1: Could not fetch";
        assert!(told.contains(expected), "{told}");
        ptrack.set_comments_error(None);

        // The ticket is as it is now, and an image that cannot be had is no
        // reason not to start it.
        leave(0);
        let comment = comment_json("c1", "Matt", "![gone](/images/20)", "2026-12-27T10:00:00.000Z");
        ptrack.add_comment("PTR-1", comment);
        let (prompt, told) = poll(in_linear_now(), cx);
        assert!(prompt.contains("/issue-images-4/image-1.png (image.png, "), "{prompt}");
        assert!(prompt.contains("\n- gone, shown as /images/20: ptrack: HTTP 404"), "{prompt}");
        assert!(told.contains("did not get 1 image of ptrack issue PTR-1"), "{told}");

        // Fewer comments than before are fine if those are all there are now,
        // and not if the server stopped before the end.
        for (all, on_record) in [(true, false), (false, true)] {
            leave(300);
            if !all {
                ptrack.set_comments_repeat_cursor(true);
                for n in 0..120 {
                    let (id, when) = (format!("more-{n}"), "2026-12-27T11:00:00.000Z");
                    ptrack.add_comment("PTR-1", comment_json(&id, "Matt", "More", when));
                }
            }
            let (prompt, told) = poll(in_linear_now(), cx);
            assert_eq!(prompt == "As it was on record", on_record, "{prompt}");
            assert_eq!(told.contains("not all of its comments could be read"), on_record, "{told}");
        }

        // Another folder that is where the worktree was gets none of them.
        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::rename(&made, format!("{made}-moved")).unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), &made).unwrap();
        ptrack.set_comments_repeat_cursor(false);
        leave(0);
        let (_, told) = poll(in_linear_now(), cx);
        assert!(told.contains("its worktree is no longer there"), "{told}");
        assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
    }

    /// What keeps a ticket from being picked up is work on that ticket, or on
    /// one of the same identifier in the same repository.
    #[gpui_kit::test]
    fn only_the_same_ticket_or_a_copy_here_is_passed_over(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo_in_root(cx);
        let (linear, ptrack, repo) = connect_both(&view, cx);
        ptrack.add_issue(ptrack_issue_json("PT-1", "On this server", "Take it", "me/pt-1"));
        let elsewhere = scratch.config.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                // On disk only, as the command line leaves them until the app
                // notices: another repository's worktree from a server used
                // before, and one here from Linear's TEM-9.
                let link = |source: &str, number: u32, id: &str, url: &str| {
                    serde_json::json!({
                        "source": source, "number": number, "title": "Under way",
                        "identifier": id, "url": url,
                    })
                };
                let links = serde_json::json!({
                    elsewhere.to_string_lossy():
                        link("ptrack", 1, "PT-1", "http://old.example.com/issue/PT-1"),
                    scratch.worktree.as_str():
                        link("linear", 9, "TEM-9", "https://linear.app/acme/issue/TEM-9/x"),
                });
                std::fs::write(scratch.config.join("issue-links.json"), links.to_string()).unwrap();
                let settings = RepoSettings {
                    issue_tracker: Some(IssueTracker::Ptrack),
                    ptrack: Some(LinearRepoConfig {
                        auto_pickup: Some(true),
                        max_concurrent: Some(3),
                        ..Default::default()
                    }),
                    ..Default::default()
                };
                let manager = core.manager.clone().unwrap();
                manager.lock().save_repo_settings(&repo.path, &settings).unwrap();
                assert!(core.active_ticket_identifiers(&repo.id).is_empty());
                core.repo_settings.insert(repo.path.clone(), settings);
                core.trigger_linear_pickup_for_repo(&repo.path, true, cx);
            });
        });
        eventually(cx, "PT-1 picked up", |cx| {
            view.read_with(cx, |app, cx| {
                worktree_of(app, &repo, IssueTracker::Ptrack, "PT-1", cx).is_some()
            })
        });
        assert_eq!(ptrack.issue_state("PT-1").as_deref(), Some("In Progress"));
        assert_eq!(ptrack.issue_state("TEM-9").as_deref(), Some("Todo"), "a copy waits");
        assert_eq!(linear.issue_state("TEM-9").as_deref(), Some("Todo"));
    }

    #[gpui_kit::test]
    fn repository_settings_start_at_the_only_tracker_connected(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo_in_root(cx);
        let (_linear, _ptrack, repo) = connect_both(&view, cx);
        let nothing = || Arc::new(MemoryStore::default());
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                let nowhere = tempest_linear::Endpoints::at("http://127.0.0.1:9");
                core.trackers.linear = provider(Auth::new(nothing(), nowhere));
            });
        });
        let shown = |cx: &mut VisualTestContext| {
            view.read_with(cx, |app, _| match &app.dialog {
                Some(DialogState { dialog: Dialog::RepoSettings { tracker, .. }, .. }) => {
                    Some(*tracker)
                }
                _ => None,
            })
        };
        view.update_in(cx, |app, window, cx| app.open_repo_settings(repo.clone(), window, cx));
        eventually(cx, "ptrack is shown", |cx| shown(cx) == Some(IssueTracker::Ptrack));

        // Looked at and saved, nothing was chosen.
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "saved", |cx| shown(cx).is_none());
        let text = std::fs::read_to_string(scratch.config.join("repo-settings.json"));
        assert!(!text.unwrap_or_default().contains("issueTracker"));

        // Neither connected: Linear, as before.
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.trackers.ptrack = provider(Auth::ptrack(nothing()));
            });
            app.open_repo_settings(repo.clone(), window, cx);
        });
        cx.run_until_parked();
        assert_eq!(shown(cx), Some(IssueTracker::Linear));
    }
}
