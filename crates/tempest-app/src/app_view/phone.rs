//! Settings → Phone: turning the phone daemon (`tempest-companion`) on
//! and off, and what it is doing.
//!
//! The daemon is a separate process with no channel into the app
//! (docs/companion-exception.md). Turning it on registers it with launchd
//! through `SMAppService` (`native::login_item`); everything shown here is
//! read from outside it: the registration, `launchctl print`, the files in
//! its data folder (`tempest_core::companion::Files`) and `GET /v1/hello`
//! on loopback.

use std::time::{Duration, Instant};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::setting::{SettingField, SettingGroup, SettingItem, SettingPage};
use gpui_kit::component::{Icon, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, Hsla, SharedString, WeakEntity, div, px};
use tempest_core::companion::{self, DaemonState, Files, Hello, LaunchdJob, Registration, Status};

use super::AppView;
use crate::native::login_item;
use crate::theme;

/// How often the page looks again while Settings is open.
const LOOK_EVERY: Duration = Duration::from_secs(2);
/// How long `hello` may take on loopback.
const PROBE_TIMEOUT: Duration = Duration::from_millis(700);

/// What was last seen of the daemon.
#[derive(Default)]
pub(super) struct Phone {
    /// `None` until looked at.
    seen: Option<Seen>,
    /// Since when the registration has been seen enabled.
    enabled_since: Option<Instant>,
    /// Registering or unregistering.
    busy: bool,
    /// Why the last attempt to turn it on or off failed.
    error: Option<String>,
}

/// One look at the daemon from outside.
struct Seen {
    registration: Registration,
    hello: Result<Hello, String>,
    state: Option<DaemonState>,
    job: Option<LaunchdJob>,
    token: Option<String>,
}

fn look(plist: &str, files: &Files) -> Seen {
    let registration = login_item::status(plist);
    let job = companion::launchd_job(companion::launchd_label());
    let hello = match registration {
        Registration::Enabled => companion::probe_hello(companion::default_port(), PROBE_TIMEOUT),
        _ => Err("off".into()),
    };
    Seen { registration, hello, state: files.read_state(), job, token: files.read_token() }
}

impl AppView {
    /// Look at the daemon every few seconds while Settings is open; and,
    /// once at startup, restart it if it runs an older build than this
    /// one (an update replaced the bundle it was started from).
    pub(super) fn watch_phone(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let restarted = cx.background_executor().spawn(async { restart_after_update() }).await;
            if let Some(why) = restarted {
                eprintln!("tempest: {why}");
            }
            loop {
                let Ok(open) = this.update(cx, |this, _| this.settings_open) else {
                    return;
                };
                if open {
                    let files = Files::of(&companion::launchd_paths());
                    let seen = cx
                        .background_executor()
                        .spawn(async move { look(&companion::plist_name(), &files) })
                        .await;
                    if this.update(cx, |this, cx| this.phone_seen(seen, cx)).is_err() {
                        return;
                    }
                }
                cx.background_executor().timer(LOOK_EVERY).await;
            }
        })
        .detach();
    }

    fn phone_seen(&mut self, seen: Seen, cx: &mut Context<Self>) {
        let enabled = seen.registration == Registration::Enabled;
        match (enabled, self.phone.enabled_since) {
            (true, None) => self.phone.enabled_since = Some(Instant::now()),
            (false, Some(_)) => self.phone.enabled_since = None,
            _ => {}
        }
        self.phone.seen = Some(seen);
        cx.notify();
    }

    /// Turn the daemon on (register it with launchd, which starts it) or
    /// off (unregister it, which stops it).
    pub(super) fn set_phone_on(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.phone.busy {
            return;
        }
        if !self.live {
            self.phone.error = Some("Not in a test.".into());
            cx.notify();
            return;
        }
        self.phone.busy = true;
        self.phone.error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let files = Files::of(&companion::launchd_paths());
            let (done, seen) = cx
                .background_executor()
                .spawn(async move {
                    let plist = companion::plist_name();
                    let done = if on {
                        login_item::register(&plist).map(|_| ())
                    } else {
                        login_item::unregister(&plist)
                    };
                    (done, look(&plist, &files))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.phone.busy = false;
                if on && seen.registration == Registration::Enabled {
                    // Starting now, whatever was seen before.
                    this.phone.enabled_since = Some(Instant::now());
                }
                this.phone.error = done.err().map(|error| {
                    if on {
                        format!("Could not turn it on: {error}")
                    } else {
                        format!("Could not turn it off: {error}")
                    }
                });
                this.phone_seen(seen, cx);
            });
        })
        .detach();
    }

    fn phone_status(&self) -> Option<Status> {
        let seen = self.phone.seen.as_ref()?;
        Some(companion::status(
            seen.registration,
            &seen.hello,
            seen.state.as_ref(),
            seen.job.as_ref(),
            self.phone.enabled_since.map_or(Duration::ZERO, |since| since.elapsed()),
            tempest_core::time::now_ms(),
        ))
    }
}

/// If the registered daemon answers with another version than this
/// Tempest's, or its binary was replaced after it started, restart it so
/// that it runs the binary in the bundle now. Only this channel's daemon
/// is ever touched. Says what it did, if anything.
fn restart_after_update() -> Option<String> {
    if login_item::status(&companion::plist_name()) != Registration::Enabled {
        return None;
    }
    let hello = companion::probe_hello(companion::default_port(), PROBE_TIMEOUT).ok()?;
    let state = Files::of(&companion::launchd_paths()).read_state();
    let binary = std::env::current_exe().ok()?.parent()?.join("tempest-companion");
    let ours = env!("CARGO_PKG_VERSION");
    if !companion::needs_restart(&hello, state.as_ref(), companion::modified_ms(&binary), ours) {
        return None;
    }
    let label = companion::launchd_label();
    Some(match companion::restart_job(label) {
        Ok(()) => format!("restarted the phone daemon ({label}), which ran {}", hello.version),
        Err(error) => format!("could not restart the phone daemon ({label}): {error}"),
    })
}

pub(super) fn phone_page(view: &WeakEntity<AppView>) -> SettingPage {
    let (reader, writer) = (view.clone(), view.clone());
    let switch = SettingField::switch(
        move |cx| {
            reader.upgrade().is_some_and(|app| {
                let app = app.read(cx);
                app.phone.seen.as_ref().is_some_and(|seen| {
                    matches!(
                        seen.registration,
                        Registration::Enabled | Registration::RequiresApproval
                    )
                })
            })
        },
        move |on, cx| {
            let _ = writer.update(cx, |this, cx| this.set_phone_on(on, cx));
        },
    );
    let status_view = view.clone();
    let details_view = view.clone();
    SettingPage::new("Phone")
        .icon(Icon::new(IconName::Network))
        .description(
            "Let the Tempest phone app see your agents. Turned on, a small background program, tempest-companion, keeps running while Tempest is closed.",
        )
        .group(
            SettingGroup::new()
                .title("Phone daemon")
                .item(
                    SettingItem::new("Let phones connect", switch)
                        .description(
                            "Registers tempest-companion as a login item, which launchd keeps running. Turning it off stops and removes it.",
                        )
                        .keywords(["phone", "companion", "mobile", "iphone", "daemon", "login item"]),
                )
                .item(
                    SettingItem::render(move |_, _, cx| status_field(&status_view, cx))
                        .keywords(["phone", "companion", "status", "running"]),
                ),
        )
        .group(
            SettingGroup::new()
                .title("Connection")
                .item(
                    SettingItem::render(move |_, _, cx| details_field(&details_view, cx))
                        .keywords(["phone", "companion", "port", "token", "log", "address"]),
                ),
        )
}

fn note(text: impl Into<SharedString>) -> gpui_kit::Div {
    div().text_size(px(12.)).text_color(theme::overlay()).child(text.into())
}

fn status_words(status: &Status) -> (Hsla, String) {
    match status {
        Status::Off => (theme::overlay(), "Off".into()),
        Status::NeedsApproval => (
            theme::yellow(),
            "Waiting for your approval in System Settings → General → Login Items".into(),
        ),
        Status::Starting => (theme::yellow(), "Starting…".into()),
        Status::Running { port, version } => {
            (theme::green(), format!("Running at 127.0.0.1:{port} (version {version})"))
        }
        Status::Failed { reason } => (theme::red(), format!("Failed: {reason}")),
    }
}

fn status_field(view: &WeakEntity<AppView>, cx: &App) -> AnyElement {
    let Some(app) = view.upgrade() else {
        return div().into_any_element();
    };
    let app = app.read(cx);
    let mut body = div().w_full().flex().flex_col().gap_2();
    let Some(seen) = app.phone.seen.as_ref() else {
        let words = if app.live { "Looking…" } else { "Not looked at in a test." };
        return body.child(note(words)).into_any_element();
    };
    if seen.registration == Registration::NotFound {
        let exe = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|dir| dir.display().to_string()))
            .unwrap_or_default();
        return body
            .child(note(format!(
                "The phone daemon can be turned on only from Tempest's app bundle, which holds it and its login item (scripts/bundle.sh). This Tempest runs from {exe}."
            )))
            .into_any_element();
    }
    let status =
        if app.phone.busy { Status::Starting } else { app.phone_status().unwrap_or(Status::Off) };
    let (color, words) = status_words(&status);
    let words = if app.phone.busy { "Working…".to_owned() } else { words };
    body = body.child(
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(div().size(px(7.)).flex_none().rounded_full().bg(color))
            .child(div().flex_1().min_w_0().text_size(px(12.)).child(words)),
    );
    if status == Status::NeedsApproval {
        body = body.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(note("macOS asks you to allow Tempest's background item before it runs."))
                .child(
                    Button::new("phone-open-login-items")
                        .outline()
                        .xsmall()
                        .label("Open Login Items")
                        .on_click(|_, _, _| login_item::open_login_items_settings()),
                ),
        );
    }
    if let Some(error) = &app.phone.error {
        body = body.child(div().text_size(px(12.)).text_color(theme::red()).child(error.clone()));
    }
    if app.paths.root() != companion::launchd_paths().root() {
        body = body.child(note(format!(
            "This Tempest uses the data folder {}, but the daemon, which launchd starts, always uses {} and the hc session {}.",
            app.paths.root().display(),
            companion::launchd_paths().root().display(),
            tempest_hc::default_session(),
        )));
    }
    body.into_any_element()
}

/// A line of monospaced text with a copy button.
fn copyable(id: &'static str, label: &str, value: String, tooltip: &'static str) -> AnyElement {
    let copied = value.clone();
    div()
        .w_full()
        .flex()
        .items_center()
        .gap_2()
        .child(div().w(px(130.)).flex_none().text_size(px(12.)).child(label.to_owned()))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .rounded_md()
                .px_2()
                .py_1()
                .bg(theme::surface0())
                .font_family("Menlo")
                .text_size(px(11.))
                .text_color(theme::subtext())
                .truncate()
                .child(value),
        )
        .child({
            let button = div().child(
                Button::new(id).ghost().xsmall().icon(IconName::Copy).tooltip(tooltip).on_click(
                    move |_, _, cx| {
                        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(copied.clone()))
                    },
                ),
            );
            #[cfg(test)]
            let button = button.debug_selector(move || id.into());
            button
        })
        .into_any_element()
}

fn details_field(view: &WeakEntity<AppView>, cx: &App) -> AnyElement {
    let token = view
        .upgrade()
        .and_then(|app| app.read(cx).phone.seen.as_ref().and_then(|seen| seen.token.clone()));
    let port = companion::default_port();
    let files = Files::of(&companion::launchd_paths());
    let mut body = div().w_full().flex().flex_col().gap_2();
    body = body
        .child(copyable(
            "phone-copy-address",
            "Address",
            format!("http://127.0.0.1:{port}/v1"),
            "Copy address",
        ))
        .child(note(format!(
            "Port {port} is this {} build's own, so that a released Tempest and a development one each run their own daemon. For now it listens on this Mac only; pairing a phone over the network comes later.",
            if tempest_core::config::is_release() { "released" } else { "development" },
        )));
    body = match token {
        Some(token) => {
            body.child(copyable("phone-copy-token", "Development token", token, "Copy token"))
        }
        None => body.child(note("The development token is made the first time the daemon runs.")),
    };
    body.child(note(
        "Temporary: the development token lets tools on this Mac use the API until phones can be paired. Pairing replaces it.",
    ))
    .child(copyable(
        "phone-copy-log",
        "Log",
        files.log().display().to_string(),
        "Copy log path",
    ))
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use gpui_kit::TestAppContext;
    use gpui_kit::component::setting::SelectIndex;

    use super::super::settings::page_index_for;
    use super::super::test_support::app_on_repo;

    #[gpui_kit::test]
    fn the_phone_page_renders_and_a_test_never_registers_the_daemon(cx: &mut TestAppContext) {
        assert_eq!(page_index_for("phone"), Some(9));
        assert_eq!(page_index_for("9"), Some(9));
        assert_eq!(page_index_for("10"), None);

        let (_scratch, view, cx) = app_on_repo(cx);
        view.update_in(cx, |app, window, cx| app.run_command("open-settings", window, cx));
        cx.run_until_parked();
        let state = view.read_with(cx, |app, _| app.settings_state.clone().expect("settings"));
        state.update(cx, |state, cx| {
            state.set_selected_index(SelectIndex { page_ix: 9, group_ix: None }, cx);
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("phone-copy-address").is_some(), "the address is shown");

        // A test is not the app proper: nothing is asked of launchd.
        view.update(cx, |app, cx| app.set_phone_on(true, cx));
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            assert!(app.phone.seen.is_none());
            assert!(!app.phone.busy);
            assert_eq!(app.phone.error.as_deref(), Some("Not in a test."));
        });
    }
}
