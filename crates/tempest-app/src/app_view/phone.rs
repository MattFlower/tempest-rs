//! Settings → Phone: turning the phone daemon (`tempest-companion`) on
//! and off, choosing where it listens, pairing phones and removing them.
//!
//! The daemon is a separate process with no channel into the app
//! (docs/companion-exception.md). Turning it on registers it with launchd
//! through `SMAppService` (`native::login_item`). Everything else goes
//! through the files in its data folder (`tempest_core::companion::store`;
//! docs/companion-api.md, "What is kept where"): the app writes what the
//! user chose, and reads what the daemon says in `state.json`. What it
//! shows of the daemon itself is the registration, `launchctl print`, and
//! `GET /v1/hello` on loopback, pinned to the daemon's certificate.

use std::time::{Duration, Instant};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::setting::{
    NumberFieldOptions, SettingField, SettingGroup, SettingItem, SettingPage,
};
use gpui_kit::component::{Icon, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, AsyncApp, Context, Hsla, SharedString, WeakEntity, div, px};
use tempest_core::companion::store::{self, Decision, Offer, Settings};
use tempest_core::companion::{
    self, CatchUp, DaemonState, Files, Hello, LaunchdJob, Registration, Status,
};

use super::AppView;
use super::core::AppCore;
use crate::native::login_item;
use crate::theme;

/// How often the page looks again while Settings is open.
const LOOK_EVERY: Duration = Duration::from_secs(2);
/// And while a pairing code is on screen, when a phone may turn up.
const LOOK_EVERY_WHILE_PAIRING: Duration = Duration::from_millis(500);
/// How long the port must stay as typed before it is written.
const PORT_SETTLES: Duration = Duration::from_millis(1200);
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
    /// The pairing code on screen. The code itself is only ever here.
    shown: Option<Shown>,
    /// How the last pairing ended, or why one could not be started.
    pairing_note: Option<(Hsla, String)>,
    /// Counts changes to the port field, so that only the last is written.
    port_edits: u64,
    /// The port as typed, until it is written.
    port_typed: Option<u16>,
    /// The settings last chosen, and whose turn it is to write them. Each
    /// write takes its turn and then what is wanted by then, so that
    /// whichever write ends last has written the latest: a switch turned
    /// off is not turned on again by an earlier write that was slow. The
    /// main thread only ever takes the first lock, which is never held
    /// across a write.
    settings_wanted: std::sync::Arc<(std::sync::Mutex<Option<Settings>>, std::sync::Mutex<()>)>,
}

/// A pairing code and its QR code.
struct Shown {
    offer: Offer,
    /// The QR code's dark squares, row by row, and how many to a side.
    squares: std::sync::Arc<Vec<bool>>,
    side: usize,
    /// The addresses the QR code names.
    addresses: Vec<String>,
}

/// One look at the daemon from outside.
struct Seen {
    registration: Registration,
    hello: Result<Hello, String>,
    state: Option<DaemonState>,
    job: Option<LaunchdJob>,
    settings: Settings,
    /// The paired phones, or why `phones.json` cannot be read.
    phones: Result<Vec<store::Phone>, String>,
}

fn look(plist: &str, files: &Files) -> Seen {
    let registration = login_item::status(plist);
    let job = companion::launchd_job(companion::launchd_label());
    let settings = files.read_settings();
    let hello = match registration {
        Registration::Enabled => companion::probe_hello(files, settings.port, PROBE_TIMEOUT),
        _ => Err("off".into()),
    };
    Seen {
        registration,
        hello,
        state: files.read_state(),
        job,
        settings,
        phones: files.read_phones().map_err(|error| error.to_string()),
    }
}

impl AppCore {
    /// Look at the daemon every few seconds while Settings is open; and,
    /// once at startup, see that it runs this build and not an older one
    /// (an update replaced the bundle it was started from).
    pub(super) fn watch_phone(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            Self::catch_up_phone(&this, cx).await;
            loop {
                let Ok(open) = this.update(cx, |this, _| this.settings_window.is_some()) else {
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
                let pairing = this.read_with(cx, |this, _| this.phone.shown.is_some());
                let wait = match pairing {
                    Ok(true) => LOOK_EVERY_WHILE_PAIRING,
                    _ => LOOK_EVERY,
                };
                cx.background_executor().timer(wait).await;
            }
        })
        .detach();
    }

    /// See to a daemon that is turned on and that launchd runs an older
    /// build of, or cannot start.
    async fn catch_up_phone(this: &WeakEntity<Self>, cx: &mut AsyncApp) {
        // The switch waits meanwhile, so that it is not turned on again
        // right after somebody turned it off.
        let free = this.update(cx, |this, _| !std::mem::replace(&mut this.phone.busy, true));
        let Ok(true) = free else {
            return;
        };
        let needed = cx
            .background_executor()
            .spawn(async { needed_after_update(&Files::of(&companion::launchd_paths())) })
            .await;
        if needed != CatchUp::Nothing {
            let said = cx
                .background_executor()
                .spawn(async move {
                    catch_up_after_update(&Files::of(&companion::launchd_paths()), needed)
                })
                .await;
            eprintln!("tempest: {said}");
        }
        let _ = this.update(cx, |this, cx| {
            this.phone.busy = false;
            cx.notify();
        });
    }

    fn phone_seen(&mut self, seen: Seen, cx: &mut Context<Self>) {
        let enabled = seen.registration == Registration::Enabled;
        match (enabled, self.phone.enabled_since) {
            (true, None) => self.phone.enabled_since = Some(Instant::now()),
            (false, Some(_)) => self.phone.enabled_since = None,
            _ => {}
        }
        // The code on screen is over once the daemon says how it ended,
        // or its five minutes are up.
        if let Some(shown) = &self.phone.shown {
            let pairing = seen
                .state
                .as_ref()
                .and_then(|state| state.pairing.as_ref())
                .filter(|pairing| pairing.id == shown.offer.id);
            let outcome = pairing.and_then(|pairing| pairing.outcome.as_deref());
            let waiting = pairing.is_some_and(|pairing| pairing.waiting.is_some());
            let over = !waiting && tempest_core::time::now_ms() >= shown.offer.ends_at();
            if let Some(outcome) = outcome {
                self.phone.pairing_note = Some(outcome_words(outcome));
                self.phone.shown = None;
            } else if over {
                self.phone.pairing_note = Some(outcome_words("expired"));
                self.phone.shown = None;
            }
        }
        self.phone.seen = Some(seen);
        cx.notify();
    }

    /// Run something that writes the daemon's files off the main thread,
    /// then look again. Never in a test, where the folder is the user's.
    fn phone_write(
        &mut self,
        cx: &mut Context<Self>,
        write: impl FnOnce(&Files) -> std::io::Result<()> + Send + 'static,
    ) {
        if !self.live {
            self.phone.error = Some("Not in a test.".into());
            cx.notify();
            return;
        }
        cx.spawn(async move |this, cx| {
            let files = Files::of(&companion::launchd_paths());
            let (done, seen) = cx
                .background_executor()
                .spawn(async move {
                    let done = write(&files);
                    (done, look(&companion::plist_name(), &files))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.phone.error =
                    done.err().map(|error| format!("Could not write the daemon's files: {error}"));
                this.phone_seen(seen, cx);
            });
        })
        .detach();
    }

    /// Change where the daemon listens, or whether phones type into
    /// shells. It follows `settings.json` within half a second for the
    /// first, and reads it at each thing typed for the second.
    fn set_phone_settings(&mut self, change: impl FnOnce(&mut Settings), cx: &mut Context<Self>) {
        let Some(seen) = self.phone.seen.as_mut() else {
            return;
        };
        let mut settings = seen.settings.clone();
        change(&mut settings);
        if settings == seen.settings {
            return;
        }
        if self.live {
            seen.settings = settings.clone();
        }
        let wanted = self.phone.settings_wanted.clone();
        *wanted.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(settings);
        self.phone_write(cx, move |files| {
            let _turn = wanted.1.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let latest = wanted.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
            match latest {
                Some(settings) => files.write_settings(&settings),
                None => Ok(()),
            }
        });
    }

    /// The port field changed. Written once it has stayed put, so that
    /// the daemon does not listen on each port typed on the way.
    fn phone_port_typed(&mut self, port: u16, cx: &mut Context<Self>) {
        self.phone.port_edits += 1;
        self.phone.port_typed = Some(port);
        let edit = self.phone.port_edits;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(PORT_SETTLES).await;
            let _ = this.update(cx, |this, cx| {
                if this.phone.port_edits != edit {
                    return;
                }
                this.phone.port_typed = None;
                if port >= store::MIN_PORT {
                    this.set_phone_settings(|settings| settings.port = port, cx);
                }
            });
        })
        .detach();
    }

    /// Show a pairing code: its hash goes to the daemon's folder, the
    /// code itself only into the QR code on screen.
    fn start_pairing(&mut self, cx: &mut Context<Self>) {
        let Some(seen) = self.phone.seen.as_ref() else {
            return;
        };
        let state = seen.state.as_ref().filter(|_| seen.hello.is_ok());
        let Some((state, fingerprint)) =
            state.and_then(|state| Some((state, state.fingerprint.clone()?)))
        else {
            self.phone.pairing_note =
                Some((theme::red(), "Turn on \"Let phones connect\" first.".into()));
            cx.notify();
            return;
        };
        if !self.live {
            self.phone.error = Some("Not in a test.".into());
            cx.notify();
            return;
        }
        let addresses = addresses_for_phones(&state.listening);
        let port = state.port;
        self.phone.pairing_note = None;
        cx.spawn(async move |this, cx| {
            let made = cx
                .background_executor()
                .spawn(async move {
                    let files = Files::of(&companion::launchd_paths());
                    let (offer, code) = Offer::new(tempest_core::time::now_ms());
                    files.write_offer(&offer)?;
                    let content = store::pairing_code(
                        &store::computer_name(),
                        &addresses,
                        port,
                        &fingerprint,
                        &code,
                    );
                    let qr = qrcode::QrCode::with_error_correction_level(
                        content.to_string().as_bytes(),
                        qrcode::EcLevel::M,
                    )
                    .map_err(std::io::Error::other)?;
                    let squares: Vec<bool> =
                        qr.to_colors().into_iter().map(|c| c == qrcode::Color::Dark).collect();
                    Ok::<_, std::io::Error>(Shown {
                        offer,
                        side: qr.width(),
                        squares: std::sync::Arc::new(squares),
                        addresses,
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match made {
                    Ok(shown) => this.phone.shown = Some(shown),
                    Err(error) => {
                        this.phone.pairing_note =
                            Some((theme::red(), format!("Could not make a pairing code: {error}")));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Take the code off the screen and out of the daemon's folder.
    fn cancel_pairing(&mut self, cx: &mut Context<Self>) {
        if self.phone.shown.take().is_some() {
            self.phone_write(cx, |files| {
                files.remove_offer();
                Ok(())
            });
        }
        cx.notify();
    }

    /// Allow or deny the phone that waits on the code on screen.
    fn decide_pairing(&mut self, allow: bool, cx: &mut Context<Self>) {
        let waiting = self.phone.seen.as_ref().and_then(|seen| {
            let pairing = seen.state.as_ref()?.pairing.as_ref()?;
            Some((pairing.id.clone(), pairing.waiting.as_ref()?.phone_id.clone()))
        });
        let Some((id, phone_id)) = waiting else {
            return;
        };
        // Only for the code this window showed.
        if self.phone.shown.as_ref().is_none_or(|shown| shown.offer.id != id) {
            return;
        }
        let decision = Decision { id, phone_id, allow };
        self.phone_write(cx, move |files| files.write_decision(&decision));
    }

    /// Unpair a phone. The daemon cuts it off as soon as it sees the file.
    fn remove_phone(&mut self, id: String, cx: &mut Context<Self>) {
        self.phone_write(cx, move |files| files.remove_phone(&id).map(|_| ()));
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
                    files.forget_register_again();
                    let done = if on {
                        login_item::register(&plist).map(|_| ())
                    } else {
                        login_item::unregister(&plist)
                    };
                    (done, look(&plist, &files))
                })
                .await;
            let enabled = on && seen.registration == Registration::Enabled;
            let _ = this.update(cx, |this, cx| {
                this.phone.busy = false;
                if enabled {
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
            // macOS may still hold on to what an older Tempest registered,
            // though it was turned off since (`ANSWERS_WITHIN`).
            if enabled {
                cx.background_executor().timer(companion::ANSWERS_WITHIN).await;
                Self::catch_up_phone(&this, cx).await;
            }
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
            seen.settings.port,
        ))
    }
}

impl AppView {
    pub(super) fn set_phone_on(&mut self, on: bool, cx: &mut Context<Self>) {
        self.core.update(cx, |core, cx| core.set_phone_on(on, cx));
    }
}

/// What macOS and the daemon say, for `companion::register_again`.
struct ThisMac<'a> {
    plist: String,
    files: &'a Files,
    /// When it was last registered: a daemon that started before that is
    /// the old one, still on its way out.
    registered_at: std::cell::Cell<u64>,
}

impl companion::Registrar for ThisMac<'_> {
    fn unregister(&self) -> Result<(), String> {
        login_item::unregister(&self.plist)
    }

    fn register(&self) -> Result<Registration, String> {
        self.registered_at.set(tempest_core::time::now_ms());
        login_item::register(&self.plist)
    }

    fn answers(&self, within: Duration) -> bool {
        let until = Instant::now() + within;
        loop {
            let started = self.files.read_state().map_or(0, |state| state.started_at);
            let port = self.files.read_settings().port;
            if started >= self.registered_at.get()
                && companion::probe_hello(self.files, port, PROBE_TIMEOUT).is_ok()
            {
                return true;
            }
            if Instant::now() >= until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    fn pause(&self, time: Duration) {
        std::thread::sleep(time);
    }
}

/// What the daemon that is turned on needs after an update, if anything:
/// to be started again, so that it runs the binary in the bundle now, or to
/// be registered again, where launchd cannot start that one. One that is off
/// is left off, and only this channel's is ever touched.
fn needed_after_update(files: &Files) -> CatchUp {
    match login_item::status(&companion::plist_name()) {
        Registration::Enabled => {}
        // Turned on, and cut short while it was being registered again.
        Registration::NotRegistered if files.register_again().exists() => {
            return CatchUp::RegisterAgain;
        }
        _ => return CatchUp::Nothing,
    }
    let daemon = std::env::current_exe().ok().and_then(|exe| companion::daemon_of(&exe));
    let hello = companion::probe_hello(files, files.read_settings().port, PROBE_TIMEOUT);
    let needed = companion::catch_up(
        companion::launchd_job(companion::launchd_label()).as_ref(),
        &hello,
        files.read_state().as_ref(),
        daemon.and_then(|daemon| companion::modified_ms(&daemon)),
        env!("CARGO_PKG_VERSION"),
    );
    // It got there, though Tempest was quit before it saw that. Left
    // behind, the file could turn on one that was turned off since.
    if needed != CatchUp::RegisterAgain && hello.is_ok() {
        files.forget_register_again();
    }
    needed
}

/// Do it, and say what was done.
fn catch_up_after_update(files: &Files, needed: CatchUp) -> String {
    let label = companion::launchd_label();
    let (what, done) = match needed {
        CatchUp::Nothing => return String::new(),
        CatchUp::Restart => ("restart", companion::restart_job(label)),
        CatchUp::RegisterAgain => {
            let mac = ThisMac {
                plist: companion::plist_name(),
                files,
                registered_at: Default::default(),
            };
            ("register", companion::register_again(files, &mac))
        }
    };
    match done {
        Ok(()) => format!("{what}ed the phone daemon ({label}) again"),
        Err(error) => format!("could not {what} the phone daemon ({label}): {error}"),
    }
}

pub(super) fn phone_page(view: &WeakEntity<AppView>) -> SettingPage {
    let (reader, writer) = (view.clone(), view.clone());
    let switch = SettingField::switch(
        move |cx| {
            reader.upgrade().is_some_and(|app| {
                let core = app.read(cx).core.read(cx);
                core.phone.seen.as_ref().is_some_and(|seen| {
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
                .title("Where phones can connect")
                .description(
                    "Nothing but this Mac itself until you choose. Whichever you choose, a phone must be paired, and everything it sends is encrypted.",
                )
                .item(
                    SettingItem::new("Local network", network_switch(view, true))
                        .description(
                            "Listens on every network this Mac joins, not only the one it is on now: a café's, a hotel's or a conference's Wi-Fi too. It also announces itself there over Bonjour, by this Mac's name, so phones can find it. Leave it off if you use Tailscale.",
                        )
                        .keywords(["phone", "wifi", "lan", "local network", "bonjour", "interface"]),
                )
                .item(
                    SettingItem::new("Tailscale", network_switch(view, false))
                        .description(
                            "Listens on this Mac's Tailscale address, which only your own tailnet can reach, wherever the phone is. Another VPN that uses Tailscale's address range (100.64.0.0/10) is taken for it.",
                        )
                        .keywords(["phone", "tailscale", "vpn", "remote", "interface"]),
                )
                .item(
                    SettingItem::new("Port", port_field(view))
                        .description(
                            "Never forward this port from your router to the internet. To reach this Mac from outside, use Tailscale.",
                        )
                        .keywords(["phone", "port", "router", "forward"]),
                )
                .item(
                    SettingItem::render({
                        let view = view.clone();
                        move |_, _, cx| listening_field(&view, cx)
                    })
                    .keywords(["phone", "address", "listening", "port"]),
                ),
        )
        .group(
            SettingGroup::new()
                .title("Pair a phone")
                .item(
                    SettingItem::render({
                        let view = view.clone();
                        move |_, _, cx| pairing_field(&view, cx)
                    })
                    .keywords(["phone", "pair", "qr", "code", "scan", "allow"]),
                ),
        )
        .group(
            SettingGroup::new()
                .title("Paired phones")
                .item(
                    SettingItem::render({
                        let view = view.clone();
                        move |_, _, cx| phones_field(&view, cx)
                    })
                    .keywords(["phone", "paired", "remove", "unpair", "last seen"]),
                ),
        )
        .group(
            SettingGroup::new()
                .title("Typing from a phone")
                .description(
                    "A paired phone can always type into your agents: answer them, send them messages, press keys. It cannot type into a shell unless you allow it here.",
                )
                .item(
                    SettingItem::new("Allow typing into shells", shells_switch(view))
                        .description(
                            "Off, a phone can watch your shell tabs but not type into them, and cannot run a shell command through an agent. On, a paired phone can run any command on this Mac and on your SSH hosts, as you: whoever holds an unlocked paired phone can read, change or delete anything you can. Only this switch changes it; no phone can turn it on. Turning it off stops shell typing at once, on terminals a phone already has open too.",
                        )
                        .keywords(["phone", "shell", "typing", "input", "keyboard", "terminal", "command"]),
                ),
        )
        .group(
            SettingGroup::new()
                .title("Details")
                .item(
                    SettingItem::render(move |_, _, cx| details_field(&details_view, cx))
                        .keywords(["phone", "companion", "certificate", "fingerprint", "log"]),
                ),
        )
}

/// The switch that lets paired phones type into shells. The daemon reads
/// it from `settings.json` each time a phone types.
fn shells_switch(view: &WeakEntity<AppView>) -> SettingField<bool> {
    let (reader, writer) = (view.clone(), view.clone());
    SettingField::switch(
        move |cx| {
            reader.upgrade().is_some_and(|app| {
                let seen = &app.read(cx).core.read(cx).phone.seen;
                seen.as_ref().is_some_and(|seen| seen.settings.shell_input)
            })
        },
        move |on, cx| {
            let _ = writer.update(cx, |this, cx| {
                this.core.update(cx, |core, cx| {
                    core.set_phone_settings(|settings| settings.shell_input = on, cx);
                });
            });
        },
    )
}

/// A switch for one of the two networks.
fn network_switch(view: &WeakEntity<AppView>, local: bool) -> SettingField<bool> {
    let (reader, writer) = (view.clone(), view.clone());
    SettingField::switch(
        move |cx| {
            reader.upgrade().is_some_and(|app| {
                app.read(cx).core.read(cx).phone.seen.as_ref().is_some_and(|seen| {
                    if local { seen.settings.local_network } else { seen.settings.tailscale }
                })
            })
        },
        move |on, cx| {
            let _ = writer.update(cx, |this, cx| {
                this.core.update(cx, |core, cx| {
                    core.set_phone_settings(
                        |settings| {
                            if local {
                                settings.local_network = on;
                            } else {
                                settings.tailscale = on;
                            }
                        },
                        cx,
                    );
                });
            });
        },
    )
}

fn port_field(view: &WeakEntity<AppView>) -> SettingField<f64> {
    let (reader, writer) = (view.clone(), view.clone());
    SettingField::number_input(
        NumberFieldOptions { min: f64::from(store::MIN_PORT), max: 65535.0, step: 1.0 },
        move |cx| {
            let port = reader.upgrade().and_then(|app| {
                let phone = &app.read(cx).core.read(cx).phone;
                phone.port_typed.or(phone.seen.as_ref().map(|seen| seen.settings.port))
            });
            f64::from(port.unwrap_or_else(companion::default_port))
        },
        move |value, cx| {
            let port = value.round().clamp(0.0, 65535.0) as u16;
            let _ = writer.update(cx, |this, cx| {
                this.core.update(cx, |core, cx| core.phone_port_typed(port, cx));
            });
        },
    )
}

/// How a pairing ended, in words.
fn outcome_words(outcome: &str) -> (Hsla, String) {
    match outcome {
        "paired" => (theme::green(), "Paired.".into()),
        "denied" => (theme::overlay(), "Not allowed. The code is cancelled.".into()),
        "timedOut" => (
            theme::yellow(),
            "A phone asked to pair and nobody answered in time. The code is cancelled.".into(),
        ),
        "expired" => (theme::overlay(), "The code ran out after five minutes.".into()),
        "tooManyWrongCodes" => (
            theme::red(),
            format!(
                "Cancelled after {} wrong codes. Someone on your network may be guessing.",
                store::MAX_WRONG_CODES
            ),
        ),
        "cancelled" => (theme::overlay(), "Cancelled.".into()),
        _ => (theme::red(), "The pairing could not be kept.".into()),
    }
}

/// The addresses to put in a QR code, from what the daemon listens on:
/// every one but loopback, or loopback alone when there is no other (the
/// iOS Simulator on this Mac can still pair then).
fn addresses_for_phones(listening: &[String]) -> Vec<String> {
    let hosts: Vec<String> = listening
        .iter()
        .filter_map(|address| Some(address.rsplit_once(':')?.0.to_owned()))
        .collect();
    let (loopback, others): (Vec<String>, Vec<String>) =
        hosts.into_iter().partition(|host| host.starts_with("127."));
    if others.is_empty() { loopback } else { others }
}

/// "3 minutes ago", for a time in ms since 1970.
fn ago(then_ms: u64, now_ms: u64) -> String {
    let seconds = now_ms.saturating_sub(then_ms) / 1000;
    let plural =
        |count: u64, unit: &str| format!("{count} {unit}{} ago", if count == 1 { "" } else { "s" });
    match seconds {
        0..120 => "just now".into(),
        120..7200 => plural(seconds / 60, "minute"),
        7200..172_800 => plural(seconds / 3600, "hour"),
        _ => plural(seconds / 86_400, "day"),
    }
}

fn listening_field(view: &WeakEntity<AppView>, cx: &App) -> AnyElement {
    let mut body = div().w_full().flex().flex_col().gap_1();
    let Some(app) = view.upgrade() else {
        return body.into_any_element();
    };
    let core = app.read(cx).core.read(cx);
    let Some(seen) = core.phone.seen.as_ref() else {
        return body.into_any_element();
    };
    let state = seen.state.as_ref().filter(|_| seen.hello.is_ok());
    let Some(state) = state else {
        return body
            .child(note("Once the daemon runs, the addresses it listens on are listed here."))
            .into_any_element();
    };
    body = body.child(note(format!("Listening on {}.", state.listening.join(", "))));
    for error in &state.listen_errors {
        body = body.child(
            div()
                .text_size(px(12.))
                .text_color(theme::red())
                .child(format!("Cannot listen on {error}")),
        );
    }
    let chosen = seen.settings.local_network || seen.settings.tailscale;
    if chosen && state.listening.iter().all(|address| address.starts_with("127.")) {
        body = body.child(note(
            "This Mac has no address on the networks you chose right now. The daemon starts listening there when it gets one.",
        ));
    }
    body.into_any_element()
}

/// The QR code: dark squares on white, with the quiet border scanners
/// need, whatever the theme.
fn qr_code(shown: &Shown) -> AnyElement {
    const QUIET: usize = 4;
    let side = shown.side;
    let cell = (232.0 / (side + 2 * QUIET) as f32).floor().max(2.0);
    let size = px(cell * (side + 2 * QUIET) as f32);
    let squares = shown.squares.clone();
    let code = gpui_kit::canvas(
        |_, _, _| (),
        move |bounds: gpui_kit::Bounds<gpui_kit::Pixels>, (), window, _| {
            window.paint_quad(gpui_kit::fill(bounds, gpui_kit::rgb(0xffffff)));
            for row in 0..side {
                let mut column = 0;
                while column < side {
                    if !squares[row * side + column] {
                        column += 1;
                        continue;
                    }
                    // One quad for a run of dark squares.
                    let start = column;
                    while column < side && squares[row * side + column] {
                        column += 1;
                    }
                    let origin = gpui_kit::point(
                        bounds.left() + px(cell * (start + QUIET) as f32),
                        bounds.top() + px(cell * (row + QUIET) as f32),
                    );
                    let run = gpui_kit::size(px(cell * (column - start) as f32), px(cell));
                    window.paint_quad(gpui_kit::fill(
                        gpui_kit::Bounds::new(origin, run),
                        gpui_kit::rgb(0x000000),
                    ));
                }
            }
        },
    )
    .size(size);
    let code = div().flex_none().child(code);
    #[cfg(test)]
    let code = code.debug_selector(|| "phone-qr".into());
    code.into_any_element()
}

fn pairing_field(view: &WeakEntity<AppView>, cx: &App) -> AnyElement {
    let mut body = div().w_full().flex().flex_col().gap_2();
    let Some(app) = view.upgrade() else {
        return body.into_any_element();
    };
    let core = app.read(cx).core.read(cx);
    let start = view.clone();
    let Some(shown) = core.phone.shown.as_ref() else {
        body = body.child(note(
            "Shows a QR code for the Tempest phone app to scan. It works once, for five minutes, and the phone is let in only when you allow it here.",
        ));
        let button = div().child(
            Button::new("phone-pair").outline().small().label("Show pairing code").on_click(
                move |_, _, cx| {
                    let _ = start.update(cx, |this, cx| {
                        this.core.update(cx, |core, cx| core.start_pairing(cx));
                    });
                },
            ),
        );
        #[cfg(test)]
        let button = button.debug_selector(|| "phone-pair".into());
        body = body.child(div().flex().child(button));
        if let Some((color, words)) = &core.phone.pairing_note {
            body = body.child(div().text_size(px(12.)).text_color(*color).child(words.clone()));
        }
        return body.into_any_element();
    };
    let pairing = core
        .phone
        .seen
        .as_ref()
        .and_then(|seen| seen.state.as_ref()?.pairing.as_ref())
        .filter(|pairing| pairing.id == shown.offer.id);
    let cancel = view.clone();
    let cancel_button = Button::new("phone-pair-cancel").ghost().small().label("Cancel").on_click(
        move |_, _, cx| {
            let _ = cancel.update(cx, |this, cx| {
                this.core.update(cx, |core, cx| core.cancel_pairing(cx));
            });
        },
    );
    // A phone has the code and waits for the answer.
    if let Some(waiting) = pairing.and_then(|pairing| pairing.waiting.as_ref()) {
        let (allow, deny) = (view.clone(), view.clone());
        let digits = format!(
            "{} {}",
            &waiting.check[..3.min(waiting.check.len())],
            waiting.check.get(3..).unwrap_or("")
        );
        return body
            .child(div().text_size(px(13.)).child(format!(
                "\u{201c}{}\u{201d} wants to pair, from {}.",
                waiting.name, waiting.from
            )))
            .child(
                div()
                    .font_family(tempest_ui::theme::mono_font())
                    .text_size(px(26.))
                    .child(digits),
            )
            .child(note(
                "Allow it only if your phone shows these same six digits. If your phone shows an error or other digits, someone else has your code: deny.",
            ))
            .children(pairing.filter(|pairing| pairing.other_phones > 0).map(|_| {
                div().text_size(px(12.)).text_color(theme::red()).child(
                    "Another phone gave this same code while this one was waiting, so more than one device has seen it. Deny unless the digits match your phone exactly.",
                )
            }))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(Button::new("phone-pair-allow").primary().small().label("Allow").on_click(
                        move |_, _, cx| {
                            let _ = allow.update(cx, |this, cx| {
                                this.core.update(cx, |core, cx| core.decide_pairing(true, cx));
                            });
                        },
                    ))
                    .child(Button::new("phone-pair-deny").outline().small().label("Deny").on_click(
                        move |_, _, cx| {
                            let _ = deny.update(cx, |this, cx| {
                                this.core.update(cx, |core, cx| core.decide_pairing(false, cx));
                            });
                        },
                    )),
            )
            .into_any_element();
    }
    let left = shown.offer.ends_at().saturating_sub(tempest_core::time::now_ms()) / 1000;
    let mut words = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_2()
        .child(div().text_size(px(13.)).child("Scan this with the Tempest app on your phone."));
    words = words.child(note(format!(
        "Good for one phone, for {}:{:02} more. It tells the phone to look for this Mac at {}. Anyone who photographs it can ask to pair, so keep it off shared screens.",
        left / 60,
        left % 60,
        shown.addresses.join(", "),
    )));
    if shown.addresses.iter().all(|address| address.starts_with("127.")) {
        words = words.child(note(
            "No network is chosen above, so only something on this Mac itself, such as the iOS Simulator, can pair.",
        ));
    }
    if let Some(pairing) = pairing.filter(|pairing| pairing.wrong_codes > 0) {
        words = words.child(div().text_size(px(12.)).text_color(theme::yellow()).child(format!(
            "{} of {} wrong codes{}. One more than that cancels this code.",
            pairing.wrong_codes,
            pairing.limit,
            pairing
                .last_wrong_from
                .as_ref()
                .map(|from| format!(", the last from {from}"))
                .unwrap_or_default(),
        )));
    } else {
        words = words.child(note(format!("{} wrong codes cancel it.", store::MAX_WRONG_CODES)));
    }
    words = words.child(div().flex().child(cancel_button));
    body.child(div().flex().gap_4().child(qr_code(shown)).child(words)).into_any_element()
}

fn phones_field(view: &WeakEntity<AppView>, cx: &App) -> AnyElement {
    let mut body = div().w_full().flex().flex_col().gap_2();
    let Some(app) = view.upgrade() else {
        return body.into_any_element();
    };
    let core = app.read(cx).core.read(cx);
    let Some(seen) = core.phone.seen.as_ref() else {
        return body.child(note("No phone is paired.")).into_any_element();
    };
    let phones = match &seen.phones {
        Ok(phones) => phones,
        Err(error) => {
            return body
                .child(div().text_size(px(12.)).text_color(theme::red()).child(format!(
                    "The list of paired phones cannot be read ({error}), so the daemon lets no phone in."
                )))
                .into_any_element();
        }
    };
    if phones.is_empty() {
        return body.child(note("No phone is paired.")).into_any_element();
    }
    let now = tempest_core::time::now_ms();
    let last_seen = seen.state.as_ref().map(|state| &state.seen);
    for (index, phone) in phones.iter().enumerate() {
        let seen_words = match last_seen.and_then(|seen| seen.get(&phone.id)) {
            Some(when) => format!("last seen {}", ago(*when, now)),
            None => "not seen since the daemon last started".into(),
        };
        let (remove, id) = (view.clone(), phone.id.clone());
        body = body.child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(div().text_size(px(13.)).truncate().child(phone.name.clone()))
                        .child(note(format!("Paired {}, {seen_words}", ago(phone.paired_at, now)))),
                )
                .child(
                    Button::new(("phone-remove", index))
                        .outline()
                        .xsmall()
                        .label("Remove")
                        .tooltip("Unpair this phone and cut its connections now")
                        .on_click(move |_, _, cx| {
                            let id = id.clone();
                            let _ = remove.update(cx, |this, cx| {
                                this.core.update(cx, |core, cx| core.remove_phone(id, cx));
                            });
                        }),
                ),
        );
    }
    body.into_any_element()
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
            (theme::green(), format!("Running on port {port} (version {version})"))
        }
        Status::Failed { reason } => (theme::red(), format!("Failed: {reason}")),
    }
}

fn status_field(view: &WeakEntity<AppView>, cx: &App) -> AnyElement {
    let Some(app) = view.upgrade() else {
        return div().into_any_element();
    };
    let core = app.read(cx).core.read(cx);
    let mut body = div().w_full().flex().flex_col().gap_2();
    let Some(seen) = core.phone.seen.as_ref() else {
        let words = if core.live { "Looking…" } else { "Not looked at in a test." };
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
        if core.phone.busy { Status::Starting } else { core.phone_status().unwrap_or(Status::Off) };
    let (color, words) = status_words(&status);
    let words = if core.phone.busy { "Working…".to_owned() } else { words };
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
    if let Some(error) = &core.phone.error {
        body = body.child(div().text_size(px(12.)).text_color(theme::red()).child(error.clone()));
    }
    if core.paths.root() != companion::launchd_paths().root() {
        body = body.child(note(format!(
            "This Tempest uses the data folder {}, but the daemon, which launchd starts, always uses {} and the hc session {}.",
            core.paths.root().display(),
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
                .font_family(tempest_ui::theme::mono_font())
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
    let fingerprint = view.upgrade().and_then(|app| {
        app.read(cx).core.read(cx).phone.seen.as_ref()?.state.as_ref()?.fingerprint.clone()
    });
    let files = Files::of(&companion::launchd_paths());
    let mut body = div().w_full().flex().flex_col().gap_2();
    body = match fingerprint {
        Some(fingerprint) => body
            .child(copyable(
                "phone-copy-fingerprint",
                "Certificate (SHA-256)",
                fingerprint,
                "Copy fingerprint",
            ))
            .child(note(
                "Phones accept only this certificate, which they learn from the QR code. The phone app shows the same fingerprint for this Mac.",
            )),
        None => body.child(note("The daemon makes its certificate the first time it runs.")),
    };
    body.child(copyable(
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
    use tempest_core::companion::store::{Offer, PairingState, Settings, WaitingPhone};
    use tempest_core::companion::{DaemonState, Hello, Registration};

    use super::super::settings::page_index_for;
    use super::super::test_support::app_on_repo;
    use super::{Seen, Shown, addresses_for_phones, ago};

    #[test]
    fn a_qr_code_names_where_phones_can_reach_the_mac() {
        let listening = ["127.0.0.1:7420".to_owned(), "192.168.1.20:7420".to_owned()];
        assert_eq!(addresses_for_phones(&listening), ["192.168.1.20"]);
        // With nothing else chosen, loopback, for the Simulator.
        assert_eq!(addresses_for_phones(&listening[..1]), ["127.0.0.1"]);
        assert_eq!(ago(0, 30_000), "just now");
        assert_eq!(ago(0, 180_000), "3 minutes ago");
        assert_eq!(ago(0, 3 * 3_600_000), "3 hours ago");
        assert_eq!(ago(0, 3 * 86_400_000), "3 days ago");
    }

    #[gpui_kit::test]
    fn the_phone_page_renders_and_a_test_never_touches_the_daemon(cx: &mut TestAppContext) {
        assert_eq!(page_index_for("phone"), Some(9));
        assert_eq!(page_index_for("9"), Some(9));
        assert_eq!(page_index_for("linear"), Some(10));
        assert_eq!(page_index_for("ptrack"), Some(11));
        assert_eq!(page_index_for("claude-cloud"), Some(12));
        assert_eq!(page_index_for("12"), Some(12));
        assert_eq!(page_index_for("pr-auto-review"), Some(13));
        assert_eq!(page_index_for("13"), Some(13));
        assert_eq!(page_index_for("14"), None);

        let (_scratch, view, cx) = app_on_repo(cx);
        view.update_in(cx, |app, window, cx| app.run_command("open-settings", window, cx));
        cx.run_until_parked();
        let state = view.read_with(cx, |app, _| app.settings_state.clone().expect("settings"));
        state.update(cx, |state, cx| {
            state.set_selected_index(SelectIndex { page_ix: 9, group_ix: None }, cx);
        });
        cx.run_until_parked();
        let show = |group: usize, cx: &mut gpui_kit::VisualTestContext| {
            state.update(cx, |state, cx| {
                state.set_selected_index(SelectIndex { page_ix: 9, group_ix: Some(group) }, cx);
            });
            cx.run_until_parked();
        };
        show(2, cx);
        assert!(cx.debug_bounds("phone-pair").is_some(), "pairing is offered");
        // "Typing from a phone", with the switch for shells.
        show(4, cx);
        show(5, cx);
        assert!(cx.debug_bounds("phone-copy-log").is_some(), "the log is shown");
        assert!(cx.debug_bounds("phone-copy-token").is_none(), "there is no token any more");

        // A test is not the app proper: nothing is asked of launchd, and
        // nothing is written to the daemon's folder, which is the user's.
        view.update(cx, |app, cx| app.set_phone_on(true, cx));
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(core.phone.seen.is_none());
            assert!(!core.phone.busy);
            assert_eq!(core.phone.error.as_deref(), Some("Not in a test."));
        });
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.phone.error = None;
                core.set_phone_settings(|settings| settings.local_network = true, cx);
                core.start_pairing(cx);
                core.remove_phone("someone".into(), cx);
            });
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(core.phone.shown.is_none());
            assert_eq!(core.phone.error.as_deref(), Some("Not in a test."));
        });
    }

    #[gpui_kit::test]
    fn a_waiting_phone_is_shown_with_its_check_digits(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        view.update_in(cx, |app, window, cx| app.run_command("open-settings", window, cx));
        cx.run_until_parked();
        let settings = view.read_with(cx, |app, _| app.settings_state.clone().expect("settings"));
        settings.update(cx, |state, cx| {
            state.set_selected_index(SelectIndex { page_ix: 9, group_ix: Some(2) }, cx);
        });
        let (offer, code) = Offer::new(tempest_core::time::now_ms());
        let seen = |pairing: Option<PairingState>| Seen {
            registration: Registration::Enabled,
            hello: Ok(Hello {
                name: "tempest-companion".into(),
                version: "1.0.0".into(),
                api_versions: vec![],
                features: vec![],
            }),
            state: Some(DaemonState {
                port: 7420,
                listening: vec!["127.0.0.1:7420".into()],
                fingerprint: Some("ab".repeat(32)),
                pairing,
                ..Default::default()
            }),
            job: None,
            settings: Settings::default(),
            phones: Ok(vec![]),
        };
        // The code is on screen, as a QR code and not as text.
        let content = tempest_core::companion::store::pairing_code(
            "Mac",
            &["127.0.0.1".to_owned()],
            7420,
            &"ab".repeat(32),
            &code,
        );
        let qr = qrcode::QrCode::new(content.to_string().as_bytes()).unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.phone.shown = Some(Shown {
                    offer: offer.clone(),
                    side: qr.width(),
                    squares: std::sync::Arc::new(
                        qr.to_colors().into_iter().map(|c| c == qrcode::Color::Dark).collect(),
                    ),
                    addresses: vec!["127.0.0.1".into()],
                });
                core.phone_seen(seen(None), cx);
            });
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("phone-qr").is_some(), "the QR code is drawn");

        // A phone turns up: Allow and Deny replace the QR code. Outside
        // the app proper, pressing one writes nothing.
        let waiting = PairingState {
            id: offer.id.clone(),
            limit: 5,
            waiting: Some(WaitingPhone {
                phone_id: "p".into(),
                name: "Sam's iPhone".into(),
                check: "481516".into(),
                from: "192.168.1.30".into(),
                since: 0,
            }),
            ..Default::default()
        };
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| core.phone_seen(seen(Some(waiting.clone())), cx));
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("phone-qr").is_none(), "the question replaces the code");
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| core.decide_pairing(true, cx));
        });
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert_eq!(core.phone.error.as_deref(), Some("Not in a test."));
            assert!(core.phone.shown.is_some());
        });

        // The daemon says it is paired: the code leaves the screen.
        let paired = PairingState { waiting: None, outcome: Some("paired".into()), ..waiting };
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| core.phone_seen(seen(Some(paired)), cx));
        });
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(core.phone.shown.is_none());
            assert_eq!(
                core.phone.pairing_note.as_ref().map(|note| note.1.as_str()),
                Some("Paired.")
            );
        });
    }
}
