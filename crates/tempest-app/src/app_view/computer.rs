//! Agents' computer use (`tempest-computer`): Settings → Computer Use,
//! where the user turns it on and chooses the apps, and the bar under the
//! title bar, where they answer an agent that asks for an app, see who is
//! using one, and stop it. The same is said in the Mac's menu bar, since
//! agents work while Tempest is behind other apps.
//!
//! What the user chose is `computerUse` in the settings, and only what is
//! chosen here changes it. The server is told of each change at once.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use futures::StreamExt as _;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::setting::{SettingField, SettingGroup, SettingItem, SettingPage};
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, Hsla, SharedString, Task, WeakEntity, deferred, div, px};
use tempest_computer::control::DRIVING_FOR;
use tempest_computer::{Approved, Granted, Server, Status};
use tempest_core::config::{ApprovedApp, ComputerUseConfig};
use tempest_ui::menu_bar_sign::{Event, MenuBarSign, Row, Sign};

use super::AppView;
use super::core::AppCore;
use crate::{native, theme};

/// How often the permissions are looked at while Settings is open.
const LOOK_EVERY: Duration = Duration::from_secs(2);
const ASK_NOTIFICATION: &str = "tempest-computer-use";

/// What can be chosen in the menu bar.
const STOP: isize = 1;
const RESUME: isize = 2;
const ANSWER: isize = 3;

#[derive(Default)]
pub(super) struct Computer {
    /// This build has the driver. Without it nothing here is shown.
    pub(super) available: bool,
    server: Option<Server>,
    starting: bool,
    /// The last server, on its way out: the next one waits for it.
    ending: Option<Task<()>>,
    status: Status,
    /// `None` until looked at.
    granted: Option<Granted>,
    error: Option<String>,
    /// In the Mac's menu bar, while there is something to say.
    sign: Option<MenuBarSign>,
}

impl AppCore {
    /// Once at startup: turn computer use on if the settings say so, and
    /// keep an eye on the permissions while Settings is open.
    pub(super) fn watch_computer(&mut self, cx: &mut Context<Self>) {
        if !self.computer.available {
            return;
        }
        self.computer_use_changed(cx);
        cx.spawn(async move |this, cx| {
            loop {
                let Ok(open) = this.update(cx, |this, _| this.settings_window.is_some()) else {
                    return;
                };
                if open {
                    let granted =
                        cx.background_executor().spawn(async { tempest_computer::granted(false) });
                    let granted = granted.await;
                    let _ = this.update(cx, |this, cx| this.computer_granted(granted, cx));
                }
                cx.background_executor().timer(LOOK_EVERY).await;
            }
        })
        .detach();
    }

    fn computer_granted(&mut self, granted: Granted, cx: &mut Context<Self>) {
        if self.computer.granted.replace(granted) != Some(granted) {
            cx.notify();
        }
    }

    fn computer_use(&self) -> ComputerUseConfig {
        self.config.computer_use.clone().unwrap_or_default()
    }

    /// Have the server do as the settings now say.
    pub(super) fn computer_use_changed(&mut self, cx: &mut Context<Self>) {
        if !self.computer.available {
            return;
        }
        let wanted = self.computer_use();
        let ids: Vec<&str> = wanted.apps.iter().map(|app| app.id.as_str()).collect();
        let approved = Approved::of(&ids);
        match &self.computer.server {
            Some(server) if wanted.enabled => {
                // Stopped before anything new is allowed, and the reverse.
                if wanted.stopped {
                    server.stop();
                }
                server.set_approved(approved);
                if !wanted.stopped {
                    server.resume();
                }
                self.computer.status = server.status();
            }
            Some(_) => {
                let server = self.computer.server.take();
                self.computer.status = Status::default();
                self.computer.ending =
                    Some(cx.background_executor().spawn(async move { drop(server) }));
            }
            None if wanted.enabled && !self.computer.starting => {
                self.start_computer(approved, wanted.stopped, cx);
            }
            None => {}
        }
        self.sync_computer_sign(cx);
        cx.notify();
    }

    fn start_computer(&mut self, approved: Approved, stopped: bool, cx: &mut Context<Self>) {
        self.computer.starting = true;
        self.computer.error = None;
        let (paths, ending) = (self.paths.clone(), self.computer.ending.take());
        let (changed, mut changes) = futures::channel::mpsc::unbounded::<()>();
        cx.spawn(async move |this, cx| {
            if let Some(ending) = ending {
                ending.await;
            }
            let started = cx.background_executor().spawn(async move {
                Server::start(&paths, approved, stopped, move || {
                    let _ = changed.unbounded_send(());
                })
            });
            let started = started.await;
            let _ = this.update(cx, |this, cx| {
                this.computer.starting = false;
                match started {
                    Ok(server) => {
                        this.computer.server = Some(server);
                        // The settings may have changed since.
                        this.computer_use_changed(cx);
                    }
                    Err(error) => {
                        this.computer.error = Some(match error.kind() {
                            std::io::ErrorKind::AddrInUse => {
                                "Another Tempest is already doing this.".into()
                            }
                            _ => format!("Could not start: {error}"),
                        });
                        cx.notify();
                    }
                }
            });
            // Ends with the server.
            while changes.next().await.is_some() {
                if this.update(cx, |this, cx| this.computer_has_news(cx)).is_err() {
                    return;
                }
            }
        })
        .detach();
    }

    fn computer_has_news(&mut self, cx: &mut Context<Self>) {
        let Some(server) = &self.computer.server else {
            return;
        };
        let was = std::mem::replace(&mut self.computer.status, server.status());
        let now = self.computer.status.clone();
        if was == now {
            return;
        }
        if self.live {
            if now.asks.is_empty() && !was.asks.is_empty() {
                native::withdraw_notification(ASK_NOTIFICATION, cx);
            }
            let new = now.asks.iter().find(|ask| !was.asks.contains(ask));
            let notifications = self.notifications_config();
            // The bar is enough for someone who is looking at Tempest.
            if let Some(ask) = new
                && cx.active_window().is_none()
                && !notifications.silenced
                && notifications.notify_on_needs_input
            {
                let text = format!(
                    "{} wants to use {}. Answer in Tempest.",
                    self.who_asks(ask.token.as_deref()),
                    ask.app.name
                );
                native::post_notification(ASK_NOTIFICATION, "Computer use", &text, cx);
            }
        }
        // The bar goes when nothing more has been done for a while.
        if now.driving.is_some_and(|driving| !driving.busy) {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(DRIVING_FOR + Duration::from_millis(100)).await;
                let _ = this.update(cx, |this, cx| {
                    this.sync_computer_sign(cx);
                    cx.notify();
                });
            })
            .detach();
        }
        self.sync_computer_sign(cx);
        cx.notify();
    }

    /// What the Mac's menu bar is to say: the same as the bar in the window.
    fn computer_sign(&self, now: Instant) -> Option<Sign> {
        self.computer.server.as_ref()?;
        let status = &self.computer.status;
        let mut rows = Vec::new();
        for ask in &status.asks {
            let who = self.who_asks(ask.token.as_deref());
            rows.push(Row::Note(format!("{who} wants to use {}", ask.app.name)));
        }
        if !rows.is_empty() {
            rows.push(Row::Choice(ANSWER, "Answer in Tempest…".into()));
        }
        let asked = status.asks.first().map(|ask| ask.app.name.as_str());
        let (symbol, title, help) = if status.stopped {
            rows.push(Row::Note("No agent can use your apps".into()));
            rows.push(Row::Choice(RESUME, "Let Agents Go On".into()));
            ("hand.raised", String::new(), "Computer use is stopped".to_owned())
        } else if let Some(driving) = status.driving_at(now) {
            let name = self.computer_app_name(&driving.app);
            let words = format!("{} is using {name}", self.who_asks(driving.token.as_deref()));
            rows.push(Row::Note(words.clone()));
            rows.push(Row::Choice(STOP, "Stop Computer Use".into()));
            // A question is marked even while an agent is at work.
            let symbol = if asked.is_some() { "questionmark.circle" } else { "cursorarrow.rays" };
            (symbol, short(&name), words)
        } else {
            let name = asked?;
            ("questionmark.circle", short(name), format!("An agent wants to use {name}"))
        };
        Some(Sign { symbol, title, help, rows })
    }

    /// The name of an approved app.
    fn computer_app_name(&self, id: &str) -> String {
        let apps = self.computer_use().apps;
        let known = apps.into_iter().find(|app| app.id.eq_ignore_ascii_case(id));
        known.map_or_else(|| id.to_owned(), |app| app.name)
    }

    /// Have the Mac's menu bar say what is so now.
    fn sync_computer_sign(&mut self, cx: &mut Context<Self>) {
        // Not in a test: the menu bar is the user's.
        if !self.live {
            return;
        }
        let Some(sign) = self.computer_sign(Instant::now()) else {
            // Not from under a menu that is open; its closing comes here.
            if self.computer.sign.as_ref().is_some_and(|sign| !sign.is_open()) {
                self.computer.sign = None;
            }
            return;
        };
        if self.computer.sign.is_none() {
            let (events, mut told) = futures::channel::mpsc::unbounded::<Event>();
            self.computer.sign = MenuBarSign::new(events);
            // Ends with the sign.
            cx.spawn(async move |this, cx| {
                while let Some(event) = told.next().await {
                    if this.update(cx, |this, cx| this.computer_sign_event(event, cx)).is_err() {
                        return;
                    }
                }
            })
            .detach();
        }
        if let Some(shown) = &mut self.computer.sign {
            shown.set(&sign);
        }
    }

    fn computer_sign_event(&mut self, event: Event, cx: &mut Context<Self>) {
        match event {
            Event::Closed => self.sync_computer_sign(cx),
            Event::Chosen(STOP) => self.set_computer_use_stopped(true, cx),
            Event::Chosen(RESUME) => self.set_computer_use_stopped(false, cx),
            // Brings Tempest forward, where the question is.
            Event::Chosen(ANSWER) => self.focus_terminal_from_notification(None, cx),
            Event::Chosen(_) => {}
        }
    }

    /// The agent in the terminal that was given this token, as the user
    /// knows it: its tab and its worktree.
    fn who_asks(&self, token: Option<&str>) -> String {
        let Some(grant) = token.and_then(|token| self.browser_tokens.get(token)) else {
            return "An agent".into();
        };
        let tab = self
            .tab_label_for_terminal(&grant.terminal_id)
            .filter(|label| !label.trim().is_empty())
            .unwrap_or_else(|| grant.agent_label.clone());
        let worktree = self.worktrees.values().flatten().find(|wt| wt.path == grant.worktree);
        match worktree {
            Some(worktree) => format!("{tab} in {}", worktree.label()),
            None => tab,
        }
    }

    fn change_computer_use(
        &mut self,
        change: impl FnOnce(&mut ComputerUseConfig),
        cx: &mut Context<Self>,
    ) {
        let mut wanted = self.computer_use();
        change(&mut wanted);
        let kept = (wanted != ComputerUseConfig::default()).then_some(wanted);
        self.change_config(|config| config.computer_use = kept, cx);
    }

    pub(super) fn set_computer_use_on(&mut self, on: bool, cx: &mut Context<Self>) {
        self.change_computer_use(
            |wanted| {
                wanted.enabled = on;
                wanted.stopped = false;
            },
            cx,
        );
        if on {
            self.ask_for_computer_permissions(cx);
        }
    }

    /// Have macOS ask the user for the permissions that are missing.
    fn ask_for_computer_permissions(&mut self, cx: &mut Context<Self>) {
        if !self.live {
            return;
        }
        cx.spawn(async move |this, cx| {
            let granted = cx.background_executor().spawn(async { tempest_computer::granted(true) });
            let granted = granted.await;
            let _ = this.update(cx, |this, cx| this.computer_granted(granted, cx));
        })
        .detach();
    }

    /// Stop every agent now, or let them go on.
    pub(super) fn set_computer_use_stopped(&mut self, stopped: bool, cx: &mut Context<Self>) {
        self.change_computer_use(|wanted| wanted.stopped = stopped, cx);
    }

    pub(super) fn approve_computer_app(
        &mut self,
        app: tempest_computer::App,
        cx: &mut Context<Self>,
    ) {
        if let Err(why) = tempest_computer::approvable(&app.id) {
            self.computer.error = Some(format!("{}: {why}.", app.name));
            cx.notify();
            return;
        }
        self.computer.error = None;
        self.change_computer_use(
            |wanted| {
                if !wanted.apps.iter().any(|known| known.id.eq_ignore_ascii_case(&app.id)) {
                    wanted.apps.push(ApprovedApp { id: app.id, name: app.name });
                }
            },
            cx,
        );
    }

    pub(super) fn deny_computer_app(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(server) = &self.computer.server {
            server.deny(id);
            self.computer.status = server.status();
            self.sync_computer_sign(cx);
            cx.notify();
        }
    }

    pub(super) fn remove_computer_app(&mut self, id: &str, cx: &mut Context<Self>) {
        self.change_computer_use(|wanted| wanted.apps.retain(|app| app.id != id), cx);
    }

    /// The app the user picked in the file dialog.
    fn add_computer_app_at(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let app = {
                let path = path.clone();
                cx.background_executor().spawn(async move { tempest_computer::app_at(&path) }).await
            };
            let _ = this.update(cx, |this, cx| match app {
                Some(app) => this.approve_computer_app(app, cx),
                None => {
                    this.computer.error = Some(format!("{} is not an app.", path.display()));
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

impl AppView {
    fn choose_computer_app(&mut self, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Let Agents Use".into()),
        });
        let core = self.core.downgrade();
        cx.spawn(async move |_, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else {
                return;
            };
            if let Some(path) = paths.into_iter().next() {
                let _ = core.update(cx, |core, cx| core.add_computer_app_at(path, cx));
            }
        })
        .detach();
    }

    /// The bar under the title bar: only there when an agent asks for an
    /// app or uses one, and while the user has them stopped.
    pub(super) fn render_computer_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let core = self.core.read(cx);
        core.computer.server.as_ref()?;
        let status = &core.computer.status;
        let mut rows: Vec<AnyElement> = Vec::new();
        for (index, ask) in status.asks.iter().enumerate() {
            let words = format!(
                "{} wants to use {} ({}). Once you allow it, agents can read and control that app as you can.",
                core.who_asks(ask.token.as_deref()),
                ask.app.name,
                ask.app.id,
            );
            let (app, id) = (ask.app.clone(), ask.app.id.clone());
            let deny =
                Button::new(("computer-deny", index)).outline().xsmall().label("Don't Allow");
            let deny = deny.on_click(cx.listener(move |this, _, _, cx| {
                this.core.update(cx, |core, cx| core.deny_computer_app(&id, cx));
            }));
            let allow = Button::new(("computer-allow", index)).primary().xsmall().label("Allow");
            let allow = allow.on_click(cx.listener(move |this, _, _, cx| {
                let app = app.clone();
                this.core.update(cx, |core, cx| core.approve_computer_app(app, cx));
            }));
            rows.push(row(
                theme::yellow(),
                words,
                [marked("computer-deny", deny), marked("computer-allow", allow)],
            ));
        }
        if status.stopped {
            let resume =
                Button::new("computer-resume").outline().xsmall().label("Let Agents Go On");
            let resume = resume.on_click(cx.listener(|this, _, _, cx| {
                this.core.update(cx, |core, cx| core.set_computer_use_stopped(false, cx));
            }));
            rows.push(row(
                theme::red(),
                "Computer use is stopped. No agent can use your apps.".into(),
                [marked("computer-resume", resume)],
            ));
        } else if let Some(driving) = status.driving_at(Instant::now()) {
            let name = core.computer_app_name(&driving.app);
            let words = format!("{} is using {name}.", core.who_asks(driving.token.as_deref()));
            let stop = Button::new("computer-stop").danger().xsmall().icon(IconName::Square);
            let stop = stop.label("Stop").on_click(cx.listener(|this, _, _, cx| {
                this.core.update(cx, |core, cx| core.set_computer_use_stopped(true, cx));
            }));
            rows.push(row(theme::blue(), words, [marked("computer-stop", stop)]));
        }
        if rows.is_empty() {
            return None;
        }
        // Drawn last, so that Stop is one click away with Settings or a
        // dialog open too: what they lay over the window would take it.
        let bar = div().w_full().flex().flex_col().occlude().children(rows);
        Some(div().w_full().flex_none().child(deferred(bar).with_priority(2)).into_any_element())
    }
}

/// A name for the menu bar, where room is scarce.
fn short(name: &str) -> String {
    const MOST: usize = 20;
    if name.chars().count() <= MOST {
        return name.to_owned();
    }
    name.chars().take(MOST - 1).chain(['…']).collect()
}

/// A button that tests can find.
fn marked(name: &'static str, button: Button) -> AnyElement {
    let button = div().flex_none().child(button);
    #[cfg(test)]
    let button = button.debug_selector(|| name.into());
    let _ = name;
    button.into_any_element()
}

fn row<const N: usize>(color: Hsla, words: String, buttons: [AnyElement; N]) -> AnyElement {
    div()
        .w_full()
        .px_3()
        .py_1()
        .flex()
        .items_center()
        .gap_2()
        .bg(theme::surface0())
        .border_b_1()
        .border_color(color)
        .text_size(px(12.))
        .child(div().size(px(7.)).flex_none().rounded_full().bg(color))
        .child(div().flex_1().min_w_0().child(words))
        .children(buttons)
        .into_any_element()
}

pub(super) fn computer_use_page(view: &WeakEntity<AppView>) -> SettingPage {
    let (reader, writer) = (view.clone(), view.clone());
    let switch = SettingField::switch(
        move |cx| {
            reader.upgrade().is_some_and(|app| app.read(cx).core.read(cx).computer_use().enabled)
        },
        move |on, cx| {
            let _ = writer.update(cx, |this, cx| {
                this.core.update(cx, |core, cx| core.set_computer_use_on(on, cx));
            });
        },
    );
    let (permissions, apps) = (view.clone(), view.clone());
    SettingPage::new("Computer Use")
        .icon(Icon::new(IconName::AppWindow))
        .description(
            "Let agents read, click and type in Mac apps you choose, behind the windows you are working in.",
        )
        .group(
            SettingGroup::new()
                .title("Computer use")
                .item(
                    SettingItem::new("Let agents use Mac apps", switch)
                        .description(
                            "Only the apps listed below. Agents that are already running can do so once they are restarted.",
                        )
                        .keywords(["computer use", "agents", "apps", "click", "type", "control"]),
                )
                .item(
                    SettingItem::render(move |_, _, cx| permissions_field(&permissions, cx))
                        .keywords(["accessibility", "screen recording", "permission", "privacy"]),
                ),
        )
        .group(
            SettingGroup::new()
                .title("Apps agents can use")
                .description(
                    "An agent can do in these apps what you can: in a browser, that includes sites you are signed in to. When an agent needs another app, Tempest asks you. Terminals, code editors, Finder, System Settings, password managers and Tempest itself can never be added.",
                )
                .item(
                    SettingItem::render(move |_, _, cx| apps_field(&apps, cx))
                        .keywords(["apps", "approve", "allow", "remove", "computer use"]),
                ),
        )
}

fn note(text: impl Into<SharedString>) -> gpui_kit::Div {
    div().text_size(px(12.)).text_color(theme::overlay()).child(text.into())
}

fn permissions_field(view: &WeakEntity<AppView>, cx: &App) -> AnyElement {
    let mut body = div().w_full().flex().flex_col().gap_2();
    let Some(app) = view.upgrade() else {
        return body.into_any_element();
    };
    let Some(granted) = app.read(cx).core.read(cx).computer.granted else {
        return body.into_any_element();
    };
    for (index, (name, has, pane)) in [
        ("Accessibility", granted.accessibility, "Privacy_Accessibility"),
        ("Screen Recording", granted.screen_recording, "Privacy_ScreenCapture"),
    ]
    .into_iter()
    .enumerate()
    {
        let (color, words) = if has {
            (theme::green(), format!("{name}: allowed"))
        } else {
            (theme::yellow(), format!("{name}: not allowed yet"))
        };
        let mut line = div()
            .flex()
            .items_center()
            .gap_2()
            .child(div().size(px(7.)).flex_none().rounded_full().bg(color))
            .child(div().flex_1().min_w_0().text_size(px(12.)).child(words));
        if !has {
            let url = format!("x-apple.systempreferences:com.apple.preference.security?{pane}");
            line = line.child(
                Button::new(("computer-permission", index))
                    .outline()
                    .xsmall()
                    .label("Open System Settings")
                    .on_click(move |_, _, cx| cx.open_url(&url)),
            );
        }
        body = body.child(line);
    }
    if !(granted.accessibility && granted.screen_recording) {
        body = body.child(note(
            "macOS has to allow Tempest both. It may ask you to quit and reopen Tempest afterwards.",
        ));
    }
    body.into_any_element()
}

fn apps_field(view: &WeakEntity<AppView>, cx: &App) -> AnyElement {
    let mut body = div().w_full().flex().flex_col().gap_2();
    let Some(app) = view.upgrade() else {
        return body.into_any_element();
    };
    let core = app.read(cx).core.read(cx);
    let apps = core.computer_use().apps;
    if apps.is_empty() {
        body = body.child(note("None yet."));
    }
    for (index, app) in apps.into_iter().enumerate() {
        let (view, id) = (view.clone(), app.id.clone());
        let remove = Button::new(("computer-remove", index)).outline().xsmall().label("Remove");
        let remove = remove.on_click(move |_, _, cx| {
            let _ = view.update(cx, |this, cx| {
                this.core.update(cx, |core, cx| core.remove_computer_app(&id, cx));
            });
        });
        body = body.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(div().flex_none().text_size(px(12.)).child(app.name))
                .child(note(app.id).flex_1().min_w_0().truncate())
                .child(marked("computer-remove", remove)),
        );
    }
    if let Some(error) = &core.computer.error {
        body = body.child(div().text_size(px(12.)).text_color(theme::red()).child(error.clone()));
    }
    let view = view.clone();
    let add = Button::new("computer-add").outline().xsmall().label("Add App…");
    let add = add.on_click(move |_, _, cx| {
        let _ = view.update(cx, |this, cx| this.choose_computer_app(cx));
    });
    body.child(div().flex().child(marked("computer-add", add))).into_any_element()
}

#[cfg(test)]
mod tests {
    use gpui_kit::component::setting::SelectIndex;
    use gpui_kit::{Entity, Modifiers, TestAppContext, VisualTestContext};
    use tempest_computer::{Request, client, control};

    use super::super::settings::page_index_for;
    use super::super::test_support::{Scratch, app_on_repo, eventually};
    use super::*;

    const APP: &str = "org.example.never-installed";

    /// Tempest with a driver in its build and computer use on. No action
    /// here gets as far as starting the driver.
    fn turned_on(cx: &mut TestAppContext) -> (Scratch, Entity<AppView>, &mut VisualTestContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        with_core(&view, cx, |core, cx| {
            core.computer.available = true;
            core.set_computer_use_on(true, cx);
        });
        eventually(cx, "computer use is on", |cx| {
            view.read_with(cx, |app, cx| app.core.read(cx).computer.server.is_some())
        });
        (scratch, view, cx)
    }

    fn with_core(
        view: &Entity<AppView>,
        cx: &mut VisualTestContext,
        act: impl FnOnce(&mut AppCore, &mut Context<AppCore>),
    ) {
        view.update(cx, |app, cx| app.core.update(cx, act));
        cx.run_until_parked();
    }

    fn click(cx: &mut VisualTestContext, name: &'static str) {
        let at = cx.debug_bounds(name).unwrap_or_else(|| panic!("{name} is not shown")).center();
        cx.simulate_click(at, Modifiers::default());
        cx.run_until_parked();
    }

    fn saved(view: &Entity<AppView>, cx: &mut VisualTestContext) -> ComputerUseConfig {
        view.read_with(cx, |app, cx| app.core.read(cx).computer_use())
    }

    fn sign(view: &Entity<AppView>, cx: &mut VisualTestContext) -> Option<Sign> {
        view.read_with(cx, |app, cx| app.core.read(cx).computer_sign(Instant::now()))
    }

    fn windows(scratch: &Scratch, app: &str) -> Result<serde_json::Value, String> {
        let socket = tempest_core::config::Paths::new(&scratch.config).computer_socket();
        client::call(&socket, Request::Windows { app: app.into() }, None)
    }

    #[gpui_kit::test]
    fn stop_stops_agents_and_stays_until_the_user_lets_them_go_on(cx: &mut TestAppContext) {
        let (scratch, view, cx) = turned_on(cx);
        let app = tempest_computer::App { id: APP.into(), name: "Example".into() };
        with_core(&view, cx, |core, cx| core.approve_computer_app(app, cx));
        assert!(cx.debug_bounds("computer-stop").is_none(), "nobody is using an app");

        // Not running, or no permission: either way an agent was at it.
        assert_eq!(sign(&view, cx), None);
        assert_ne!(windows(&scratch, APP).unwrap_err(), control::STOPPED);
        eventually(cx, "the bar shows it", |cx| cx.debug_bounds("computer-stop").is_some());
        let shown = sign(&view, cx).unwrap();
        assert_eq!(shown.title, "Example");
        assert_eq!(
            shown.rows,
            [
                Row::Note("An agent is using Example".into()),
                Row::Choice(STOP, "Stop Computer Use".into()),
            ]
        );
        // With Settings open too, whose backdrop covers the window.
        view.update_in(cx, |app, window, cx| app.run_command("open-settings", window, cx));
        cx.run_until_parked();
        click(cx, "computer-stop");
        view.read_with(cx, |app, _| assert!(app.settings_open));
        assert_eq!(windows(&scratch, APP).unwrap_err(), control::STOPPED);
        assert!(saved(&view, cx).stopped, "a restart of Tempest does not undo it");

        click(cx, "computer-resume");
        assert_ne!(windows(&scratch, APP).unwrap_err(), control::STOPPED);
        assert!(!saved(&view, cx).stopped);

        // The same from the Mac's menu bar.
        with_core(&view, cx, |core, cx| core.computer_sign_event(Event::Chosen(STOP), cx));
        assert_eq!(windows(&scratch, APP).unwrap_err(), control::STOPPED);
        let rows = sign(&view, cx).unwrap().rows;
        assert!(rows.contains(&Row::Choice(RESUME, "Let Agents Go On".into())));
        with_core(&view, cx, |core, cx| core.computer_sign_event(Event::Chosen(RESUME), cx));
        assert_ne!(windows(&scratch, APP).unwrap_err(), control::STOPPED);
    }

    #[test]
    fn long_names_are_shortened_for_the_menu_bar() {
        assert_eq!(short("TextEdit"), "TextEdit");
        assert_eq!(short("Ünïcödé Äpplication Suite"), "Ünïcödé Äpplication…");
    }

    #[cfg(target_os = "macos")]
    #[gpui_kit::test]
    fn an_agent_asks_for_an_app_and_the_user_answers(cx: &mut TestAppContext) {
        let (scratch, view, cx) = turned_on(cx);
        let socket = tempest_core::config::Paths::new(&scratch.config).computer_socket();
        let mut token = String::new();
        with_core(&view, cx, |core, _| {
            token = core.mint_browser_token(
                scratch.worktree.clone(),
                "term-1".into(),
                "claude",
                "Claude".into(),
            );
            assert_eq!(core.who_asks(Some(&token)), "Claude in default");
            assert_eq!(core.who_asks(Some("made up")), "An agent");
        });
        for (id, button, allowed) in [
            ("com.apple.TextEdit", "computer-allow", true),
            ("com.apple.calculator", "computer-deny", false),
        ] {
            let (socket, token) = (socket.clone(), token.clone());
            let asking = std::thread::spawn(move || {
                client::call(&socket, Request::RequestApp { app: id.into() }, Some(token))
            });
            eventually(cx, "the user is asked", |cx| cx.debug_bounds(button).is_some());
            let shown = sign(&view, cx).unwrap();
            assert_eq!(shown.symbol, "questionmark.circle");
            assert!(shown.rows.contains(&Row::Choice(ANSWER, "Answer in Tempest…".into())));
            click(cx, button);
            assert_eq!(sign(&view, cx), None, "answered");
            assert_eq!(asking.join().unwrap().is_ok(), allowed, "{id}");
            assert!(cx.debug_bounds(button).is_none(), "answered");
        }
        let apps = saved(&view, cx).apps;
        assert_eq!(
            apps,
            [ApprovedApp { id: "com.apple.TextEdit".into(), name: "TextEdit".into() }]
        );
    }

    #[gpui_kit::test]
    fn turning_it_off_and_on_again_works_at_once(cx: &mut TestAppContext) {
        let (scratch, view, cx) = turned_on(cx);
        with_core(&view, cx, |core, cx| {
            core.set_computer_use_on(false, cx);
            core.set_computer_use_on(true, cx);
            core.set_computer_use_on(false, cx);
        });
        let socket = tempest_core::config::Paths::new(&scratch.config).computer_socket();
        eventually(cx, "it is off", |_| !socket.exists());
        with_core(&view, cx, |core, cx| core.set_computer_use_on(true, cx));
        eventually(cx, "it is on again", |cx| {
            view.read_with(cx, |app, cx| {
                let computer = &app.core.read(cx).computer;
                assert_eq!(computer.error, None);
                computer.server.is_some()
            })
        });
        assert!(windows(&scratch, APP).unwrap_err().contains("not approved"));
    }

    #[gpui_kit::test]
    fn the_page_lists_the_apps_and_is_only_there_with_the_driver(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let page = page_index_for("computer-use").unwrap();
        view.update_in(cx, |app, window, cx| app.open_settings_on_page("computer-use", window, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("computer-add").is_none());

        with_core(&view, cx, |core, cx| {
            core.computer.available = true;
            let app = |id: &str| tempest_computer::App { id: id.into(), name: "Example".into() };
            core.approve_computer_app(app(APP), cx);
            core.approve_computer_app(app("com.apple.Terminal"), cx);
            assert!(core.computer.error.as_deref().unwrap().contains("never"));
        });
        let state = view.read_with(cx, |app, _| app.settings_state.clone().unwrap());
        state.update(cx, |state, cx| {
            state.set_selected_index(SelectIndex { page_ix: page, group_ix: Some(1) }, cx);
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("computer-add").is_some());
        assert_eq!(saved(&view, cx).apps.len(), 1);
        click(cx, "computer-remove");
        assert!(saved(&view, cx).apps.is_empty());
    }
}
