//! Keeping a released Tempest up to date. The work is in
//! `tempest_core::update`; this is when it happens and what the user is
//! asked.
//!
//! A released build installed from the download or the install script
//! looks for a newer release a minute after launch and every six hours
//! after that, unless "Check for updates automatically" is off. What it
//! finds is shown in the status bar; nothing is downloaded or replaced
//! until the user says so, either by answering the question that button
//! (or "Check for Updates…") asks, or by turning on "Install updates
//! when Tempest quits" in the settings. The app is replaced only after it
//! has quit, by a script that waits for it (see
//! `tempest_core::update::SWAP_SCRIPT`). A copy installed by Homebrew is
//! told to use `brew upgrade --cask tempest`; a development build never
//! looks.

use std::path::PathBuf;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::{Disableable, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, AnyWindowHandle, Context, Window};
use tempest_core::config::SessionsOnQuit;
use tempest_core::update::{self, InstallSource, Release, Staged};

use super::AppView;
use super::core::AppCore;

/// How long after launch the first check waits, so it never competes
/// with opening the worktrees.
const FIRST_CHECK: Duration = Duration::from_secs(60);
const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
/// How much of the release notes the question shows.
const NOTES_SHOWN: usize = 700;
/// The notice a check puts up while it runs, cleared when it answers.
const CHECKING: &str = "Checking for updates…";

#[derive(Default)]
pub(super) struct Updates {
    /// The release the user chose to skip (kept in layout.json).
    pub(super) skipped: Option<String>,
    /// How this copy was installed, and its bundle, once looked up.
    source: Option<(InstallSource, Option<PathBuf>)>,
    checking: bool,
    /// A newer release, found and not yet installed.
    found: Option<Release>,
    downloading: bool,
    /// The newer release, downloaded and checked.
    ready: Option<Staged>,
    /// The user answered "Install When I Quit" (or "Install and Restart").
    agreed: bool,
    /// A quit to install and reopen is under way. Cleared if that quit is
    /// cancelled, so a later ordinary quit does not reopen Tempest.
    restarting: bool,
    /// "Install and Restart" was chosen while the download was under way.
    restart_when_ready: bool,
    /// The release a Homebrew user was last told about.
    told_homebrew: Option<String>,
}

impl Updates {
    /// Whether the downloaded update goes in when Tempest quits: the user
    /// agreed to it, or `automatic` (the setting, as it is now) says so.
    fn installs_on_quit(&self, automatic: bool) -> bool {
        self.ready.is_some() && (self.agreed || self.restarting || automatic)
    }

    /// The command that replaces the app as it quits, if it is to.
    pub(super) fn swap_on_quit(&self, automatic: bool) -> Option<Vec<String>> {
        if !self.installs_on_quit(automatic) {
            return None;
        }
        let staged = self.ready.as_ref()?;
        let (source, bundle) = self.source.as_ref()?;
        if !source.updates_itself() {
            return None;
        }
        Some(update::swap_command(
            std::process::id(),
            &staged.app,
            bundle.as_ref()?,
            update::TEAM_ID,
            self.restarting,
        ))
    }

    /// The quit was cancelled: whatever it was for, Tempest stays.
    pub(super) fn quit_cancelled(&mut self) {
        self.restarting = false;
    }
}

/// What a check found, worked out off the main thread.
enum Checked {
    NotHere(InstallSource),
    Failed(String),
    UpToDate,
    Newer(Release),
}

/// Look up how this copy was installed (once) and, where an update could
/// be offered, the latest release. Blocks.
fn check(
    known: Option<(InstallSource, Option<PathBuf>)>,
) -> ((InstallSource, Option<PathBuf>), Checked) {
    let source = known.unwrap_or_else(update::detect_install_source);
    if !source.0.checks_for_updates() {
        let kind = source.0.clone();
        return (source, Checked::NotHere(kind));
    }
    let checked = match update::fetch_latest(&update::Feed::default()) {
        Err(error) => Checked::Failed(error),
        Ok(release) if release.is_newer_than(&update::current_version()) => Checked::Newer(release),
        Ok(_) => Checked::UpToDate,
    };
    (source, checked)
}

/// Clear downloads that are of no more use, and read what the last swap
/// said. Blocks. Why it failed, if it did.
fn tidy_after_last_update() -> Option<String> {
    update::clear_old_downloads(&update::updates_dir(), &update::current_version());
    let log = update::swap_log();
    let said = std::fs::read_to_string(&log).ok()?;
    // Read once: the next launch does not say it again.
    let _ = std::fs::rename(&log, log.with_extension("log.previous"));
    update::swap_failure(&said)
}

fn shortened(notes: &str) -> String {
    let notes = notes.trim();
    if notes.chars().count() <= NOTES_SHOWN {
        return notes.to_owned();
    }
    let cut: String = notes.chars().take(NOTES_SHOWN).collect();
    let cut = cut.rsplit_once('\n').map_or(cut.as_str(), |(kept, _)| kept);
    format!("{cut}\n…")
}

impl AppCore {
    pub(super) fn installs_updates_automatically(&self) -> bool {
        self.config.install_updates_on_quit == Some(true)
    }

    /// The command to start as Tempest quits, if an update goes in then.
    pub(super) fn update_swap_on_quit(&self) -> Option<Vec<String>> {
        self.updates.swap_on_quit(self.installs_updates_automatically())
    }

    /// At launch, in a released build: say if the last update failed, then
    /// check now and then, while the setting allows.
    pub(super) fn watch_for_updates(&mut self, cx: &mut Context<Self>) {
        if !tempest_core::config::is_release() {
            return;
        }
        let task = cx.spawn(async move |this, cx| {
            let failed = cx.background_executor().spawn(async { tidy_after_last_update() }).await;
            if let Some(why) = failed {
                let _ = this.update(cx, |this, cx| {
                    this.notice = Some(format!("The last update was not installed: {why}"));
                    cx.notify();
                });
            }
            cx.background_executor().timer(FIRST_CHECK).await;
            loop {
                let Ok(wanted) = this.update(cx, |this, _| {
                    this.config.check_for_updates != Some(false)
                        && !this.updates.checking
                        && this.updates.ready.is_none()
                        && !this.updates.downloading
                }) else {
                    return;
                };
                if wanted {
                    let Ok(known) = this.update(cx, |this, _| {
                        this.updates.checking = true;
                        this.updates.source.clone()
                    }) else {
                        return;
                    };
                    let (source, checked) =
                        cx.background_executor().spawn(async move { check(known) }).await;
                    let stop = matches!(&checked, Checked::NotHere(_));
                    if this
                        .update(cx, |this, cx| this.checked_in_background(source, checked, cx))
                        .is_err()
                        || stop
                    {
                        return;
                    }
                }
                cx.background_executor().timer(CHECK_EVERY).await;
            }
        });
        self._tasks.push(task);
    }

    fn checked_in_background(
        &mut self,
        source: (InstallSource, Option<PathBuf>),
        checked: Checked,
        cx: &mut Context<Self>,
    ) {
        self.updates.checking = false;
        let homebrew = source.0 == InstallSource::Homebrew;
        let self_updates = source.0.updates_itself();
        self.updates.source = Some(source);
        // "Check for Updates…" asked while this check ran: it answers.
        let asked = self.notice.as_deref() == Some(CHECKING);
        if asked {
            self.notice = Some(match &checked {
                Checked::NotHere(source) => source.explanation().to_owned(),
                Checked::Failed(error) => format!("Could not check for updates: {error}"),
                Checked::UpToDate => {
                    format!("Tempest {} is the latest version.", update::current_version())
                }
                Checked::Newer(release) => {
                    format!("Tempest {} is available: see the status bar.", release.version)
                }
            });
        }
        // Otherwise a failed background check is not worth a word: the
        // next one may work, and "Check for Updates…" says what went wrong.
        let Checked::Newer(release) = checked else {
            cx.notify();
            return;
        };
        let version = release.version.to_string();
        if !asked && self.updates.skipped.as_deref() == Some(version.as_str()) {
            return;
        }
        if homebrew {
            if asked || self.updates.told_homebrew.as_deref() != Some(version.as_str()) {
                self.updates.told_homebrew = Some(version.clone());
                self.notice = Some(format!(
                    "Tempest {version} is available. Tempest was installed with Homebrew: run `{}` to update it.",
                    update::BREW_UPGRADE
                ));
            }
            cx.notify();
            return;
        }
        self.updates.found = Some(release.clone());
        if self_updates && self.installs_updates_automatically() {
            // Agreed to in the settings: ready by the time Tempest quits.
            self.download_update(release, None, cx);
        }
        cx.notify();
    }

    /// The update settings changed: start what they now ask for.
    pub(super) fn update_settings_changed(&mut self, cx: &mut Context<Self>) {
        let self_updates = self.updates.source.as_ref().is_some_and(|(s, _)| s.updates_itself());
        let wanted = self_updates
            && self.installs_updates_automatically()
            && self.updates.ready.is_none()
            && !self.updates.downloading;
        if let Some(release) = self.updates.found.clone().filter(|_| wanted) {
            self.download_update(release, None, cx);
        }
    }

    /// What a restart does to the terminals and agents, as things stand.
    fn restart_consequence(&self) -> &'static str {
        if self.host.is_none() {
            "Without herdr-core, restarting ends every terminal and agent open in Tempest."
        } else if self.sessions_on_quit == SessionsOnQuit::Stop {
            "Your settings stop terminals and agents when Tempest quits; Tempest asks first if any are busy."
        } else {
            "Terminals and agents keep running in herdr-core meanwhile."
        }
    }

    /// Download a release off the main thread, check it, and keep it for
    /// the quit. Given the window, quit as soon as it is ready and open
    /// the new version.
    fn download_update(
        &mut self,
        release: Release,
        restart_in: Option<AnyWindowHandle>,
        cx: &mut Context<Self>,
    ) {
        if self.updates.downloading {
            return;
        }
        self.updates.downloading = true;
        cx.notify();
        let work = async move {
            update::download(&release, &update::Feed::default(), &update::updates_dir())
        };
        cx.spawn(async move |this, cx| {
            let staged = cx.background_executor().spawn(work).await;
            let ready =
                this.update(cx, |this, cx| this.update_downloaded(staged, cx)).unwrap_or(false);
            if ready && let Some(handle) = restart_in {
                let target = this
                    .read_with(cx, |core, _| {
                        core.windows
                            .iter()
                            .find(|w| w.handle == handle)
                            .and_then(|w| w.view.upgrade())
                    })
                    .ok()
                    .flatten();
                if let Some(view) = target {
                    let _ = cx.update_window(handle, |_, window, cx| {
                        view.update(cx, |view, cx| view.restart_to_update(window, cx));
                    });
                }
            }
        })
        .detach();
    }

    /// Keep a finished download. Whether it can be installed.
    fn update_downloaded(
        &mut self,
        staged: Result<Staged, String>,
        cx: &mut Context<Self>,
    ) -> bool {
        self.updates.downloading = false;
        let ready = match staged {
            Ok(staged) => {
                if std::mem::take(&mut self.updates.restart_when_ready) {
                    // Asked for while a background download ran, which has
                    // no window to quit from: the status bar does it.
                    self.notice = Some(format!(
                        "Tempest {} is ready. Click “Restart to Update” in the status bar.",
                        staged.version
                    ));
                }
                self.updates.ready = Some(staged);
                true
            }
            Err(error) => {
                self.updates.agreed = false;
                self.updates.restart_when_ready = false;
                self.notice = Some(format!("The update was not installed: {error}"));
                false
            }
        };
        cx.notify();
        ready
    }
}

impl AppView {
    /// "Check for Updates…": always says what it found.
    pub(super) fn check_for_updates_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !tempest_core::config::is_release() {
            self.core.update(cx, |core, cx| {
                core.notice = Some(InstallSource::Development.explanation().to_owned());
                cx.notify();
            });
            return;
        }
        let existing = {
            let core = self.core.read(cx);
            core.updates
                .found
                .clone()
                .map(|found| (found, core.updates.downloading, core.updates.ready.is_some()))
        };
        if let Some((found, downloading, ready)) = existing {
            if downloading {
                self.core.update(cx, |core, cx| {
                    core.notice = Some(format!(
                        "Tempest {} is being downloaded. The status bar says when it is ready.",
                        found.version
                    ));
                    cx.notify();
                });
                return;
            }
            if ready {
                self.ask_to_install(found, window, cx);
                return;
            }
        }
        let known = self.core.update(cx, |core, cx| {
            core.notice = Some(CHECKING.to_owned());
            cx.notify();
            if core.updates.checking {
                // The background check under way answers.
                return None;
            }
            core.updates.checking = true;
            Some(core.updates.source.clone())
        });
        let Some(known) = known else {
            return;
        };
        cx.spawn_in(window, async move |this, cx| {
            let (source, checked) =
                cx.background_executor().spawn(async move { check(known) }).await;
            let _ = this.update_in(cx, |this, window, cx| {
                let ask = this.core.update(cx, |core, cx| {
                    core.updates.checking = false;
                    let homebrew = source.0 == InstallSource::Homebrew;
                    core.updates.source = Some(source);
                    let current = update::current_version();
                    let mut ask = None;
                    core.notice = match checked {
                        Checked::NotHere(source) => Some(source.explanation().to_owned()),
                        Checked::Failed(error) => {
                            Some(format!("Could not check for updates: {error}"))
                        }
                        Checked::UpToDate => {
                            Some(format!("Tempest {current} is the latest version."))
                        }
                        Checked::Newer(release) if homebrew => Some(format!(
                            "Tempest {} is available (you have {current}). Tempest was installed with Homebrew: run `{}` to update it.",
                            release.version,
                            update::BREW_UPGRADE
                        )),
                        Checked::Newer(release) => {
                            core.updates.found = Some(release.clone());
                            ask = Some(release);
                            None
                        }
                    };
                    cx.notify();
                    ask
                });
                if let Some(release) = ask {
                    this.ask_to_install(release, window, cx);
                }
            });
        })
        .detach();
    }

    /// Ask whether to install a release, and do what the answer says.
    pub(super) fn ask_to_install(
        &mut self,
        release: Release,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (self_updates, ready, consequence) = {
            let core = self.core.read(cx);
            (
                core.updates.source.as_ref().is_none_or(|(s, _)| s.updates_itself()),
                core.updates.ready.as_ref().is_some_and(|staged| staged.version == release.version),
                core.restart_consequence(),
            )
        };
        let mut detail = format!("You have {}.", update::current_version());
        let notes = shortened(&release.notes);
        if !notes.is_empty() {
            detail.push_str("\n\n");
            detail.push_str(&notes);
        }
        detail.push_str("\n\n");
        let title = format!("Tempest {} is available", release.version);
        if !self_updates {
            detail.push_str(
                "Self-update is not available on this platform yet. Open the GitHub release page to download it, or re-run the install script.",
            );
            let answer = window.prompt(
                gpui_kit::PromptLevel::Info,
                &title,
                Some(&detail),
                &["Open Release Page", "Skip This Version", "Not Now"],
                cx,
            );
            cx.spawn_in(window, async move |this, cx| {
                let Ok(answer) = answer.await else {
                    return;
                };
                let _ = this.update_in(cx, |this, _, cx| {
                    match answer {
                        0 => {
                            if release.page.starts_with("https://") {
                                cx.open_url(&release.page);
                            }
                        }
                        1 => {
                            this.core.update(cx, |core, cx| {
                                core.updates.skipped = Some(release.version.to_string());
                                core.updates.found = None;
                                cx.notify();
                            });
                            this.save_layout(cx);
                        }
                        _ => {}
                    }
                    cx.notify();
                });
            })
            .detach();
            return;
        }
        detail.push_str(if ready {
            "It is downloaded and checked. Tempest restarts to install it."
        } else {
            "It is downloaded from GitHub and checked before it replaces this copy: its checksum, its signature by Tempest's developer, and Apple's notarisation. Tempest restarts to install it."
        });
        detail.push(' ');
        detail.push_str(consequence);
        let answers: &[&str] = if ready {
            &["Restart Now", "When I Quit", "Not Now"]
        } else {
            &["Install and Restart", "Install When I Quit", "Skip This Version", "Not Now"]
        };
        let answer = window.prompt(gpui_kit::PromptLevel::Info, &title, Some(&detail), answers, cx);
        cx.spawn_in(window, async move |this, cx| {
            let Ok(answer) = answer.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                match (ready, answer) {
                    (true, 0) => this.restart_to_update(window, cx),
                    (true, 1) => {
                        this.core.update(cx, |core, cx| {
                            core.updates.agreed = true;
                            cx.notify();
                        });
                    }
                    (false, 0) => {
                        let handle = window.window_handle();
                        this.core.update(cx, |core, cx| {
                            core.updates.agreed = true;
                            if core.updates.downloading {
                                core.updates.restart_when_ready = true;
                            } else {
                                core.download_update(release, Some(handle), cx);
                            }
                            cx.notify();
                        });
                    }
                    (false, 1) => {
                        this.core.update(cx, |core, cx| {
                            core.updates.agreed = true;
                            core.download_update(release, None, cx);
                            cx.notify();
                        });
                    }
                    (false, 2) => {
                        this.core.update(cx, |core, cx| {
                            core.updates.skipped = Some(release.version.to_string());
                            core.updates.found = None;
                            cx.notify();
                        });
                        this.save_layout(cx);
                    }
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Quit, put the downloaded update in place, and open it.
    fn restart_to_update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.core.read(cx).updates.ready.is_none() {
            return;
        }
        self.core.update(cx, |core, _| core.updates.restarting = true);
        self.request_quit(window, cx);
    }

    /// The status bar's word on an update, when there is one.
    pub(super) fn render_update_pill(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let core = self.core.read(cx);
        let found = core.updates.found.as_ref()?;
        let version = found.version.to_string();
        let goes_in_on_quit = core.updates.installs_on_quit(core.installs_updates_automatically());
        let downloading = core.updates.downloading;
        let ready = core.updates.ready.is_some();
        let (label, tip) = if downloading {
            (format!("Downloading {version}"), "The update is being downloaded and checked")
        } else if goes_in_on_quit {
            (format!("Restart to Update to {version}"), "Installed when Tempest quits, or now")
        } else if ready {
            (format!("Update to {version}"), "Downloaded and ready to install")
        } else {
            (format!("Update to {version}"), "A new version of Tempest is available")
        };
        let release = found.clone();
        Some(
            Button::new("status-update")
                .ghost()
                .xsmall()
                .icon(IconName::ArrowUp)
                .label(label)
                .disabled(downloading)
                .tooltip(tip)
                .on_click(cx.listener(move |this, _, window, cx| {
                    let installs_on_quit = {
                        let core = this.core.read(cx);
                        core.updates.installs_on_quit(core.installs_updates_automatically())
                    };
                    if installs_on_quit {
                        this.restart_to_update(window, cx);
                    } else {
                        this.ask_to_install(release.clone(), window, cx);
                    }
                }))
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::app_on_repo;
    use super::*;
    use gpui_kit::TestAppContext;

    fn release(version: &str) -> Release {
        tempest_core::update::parse_release(&format!(
            r#"{{"tag_name": "v{version}", "body": "Added:\n- More", "html_url": "x", "assets": []}}"#
        ))
        .unwrap()
    }

    fn direct() -> (InstallSource, Option<PathBuf>) {
        (InstallSource::Direct, Some(PathBuf::from("/Applications/Tempest.app")))
    }

    fn staged(version: &str) -> Staged {
        Staged {
            version: release(version).version,
            app: PathBuf::from(format!("/c/{version}/unpacked/Tempest.app")),
            dir: PathBuf::from(format!("/c/{version}")),
        }
    }

    #[gpui_kit::test]
    fn a_development_build_says_it_does_not_update_itself(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        view.update_in(cx, |app, window, cx| app.run_command("check-for-updates", window, cx));
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert_eq!(core.notice.as_deref(), Some(InstallSource::Development.explanation()));
            assert!(core.updates.found.is_none());
        });
    }

    #[gpui_kit::test]
    fn a_release_found_in_the_background_is_offered_and_can_be_skipped(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.notice = Some("herdr-core did not start".to_owned());
                core.checked_in_background(direct(), Checked::Newer(release("99.0.0")), cx);
                assert!(core.updates.found.is_some(), "shown in the status bar");
                assert!(!core.updates.downloading, "nothing is downloaded unasked");
                assert!(core.update_swap_on_quit().is_none(), "and nothing replaced");
            });
            assert!(app.render_update_pill(cx).is_some());
        });
        view.update_in(cx, |app, window, cx| app.ask_to_install(release("99.0.0"), window, cx));
        cx.simulate_prompt_answer("Skip This Version");
        cx.run_until_parked();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                assert_eq!(core.notice.as_deref(), Some("herdr-core did not start"), "left alone");
                assert_eq!(core.updates.skipped.as_deref(), Some("99.0.0"));
                assert!(core.updates.found.is_none());
            });
            assert!(app.render_update_pill(cx).is_none());
            // Found again, the skipped one is not offered; a later one is.
            app.core.update(cx, |core, cx| {
                core.checked_in_background(direct(), Checked::Newer(release("99.0.0")), cx);
                assert!(core.updates.found.is_none());
                core.checked_in_background(direct(), Checked::Newer(release("99.0.1")), cx);
                assert!(core.updates.found.is_some());
            });
        });
    }

    #[gpui_kit::test]
    fn a_check_already_under_way_answers_the_user(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.notice = Some(CHECKING.to_owned());
                core.checked_in_background(direct(), Checked::UpToDate, cx);
                assert!(core.notice.as_deref().unwrap().ends_with("is the latest version."));
                core.notice = Some(CHECKING.to_owned());
                core.checked_in_background(direct(), Checked::Failed("GitHub said: no".into()), cx);
                assert_eq!(
                    core.notice.as_deref(),
                    Some("Could not check for updates: GitHub said: no")
                );
                // Unasked, a failure says nothing.
                core.notice = None;
                core.checked_in_background(direct(), Checked::Failed("offline".into()), cx);
                assert_eq!(core.notice, None);
            });
        });
    }

    #[gpui_kit::test]
    fn homebrew_is_told_to_use_brew(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                let homebrew =
                    (InstallSource::Homebrew, Some(PathBuf::from("/Applications/Tempest.app")));
                core.checked_in_background(homebrew, Checked::Newer(release("99.0.0")), cx);
                assert!(core.notice.as_deref().unwrap().contains("brew upgrade --cask tempest"));
                assert!(core.updates.found.is_none(), "nothing to install from here");
                assert!(core.update_swap_on_quit().is_none());
            });
        });
    }

    #[gpui_kit::test]
    fn a_downloaded_update_is_swapped_in_on_quit_only_when_agreed(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.updates.source = Some(direct());
                core.updates.found = Some(release("99.0.0"));
                assert!(core.update_downloaded(Ok(staged("99.0.0")), cx));
                assert!(core.update_swap_on_quit().is_none(), "downloaded is not agreed");
                core.updates.agreed = true;
                let command = core.update_swap_on_quit().unwrap();
                assert_eq!(
                    command[4..],
                    [
                        std::process::id().to_string().as_str(),
                        "/c/99.0.0/unpacked/Tempest.app",
                        "/Applications/Tempest.app",
                        update::TEAM_ID,
                        "0"
                    ]
                );
                // A copy that cannot update itself is never replaced.
                core.updates.source = Some((
                    InstallSource::Homebrew,
                    Some(PathBuf::from("/Applications/Tempest.app")),
                ));
                assert!(core.update_swap_on_quit().is_none());
                // A failed download says why and installs nothing.
                core.updates.source = Some(direct());
                core.updates.ready = None;
                assert!(!core.update_downloaded(Err("it is signed by team X".into()), cx));
                assert!(core.notice.as_deref().unwrap().contains("signed by team X"));
                assert!(!core.updates.agreed);
                assert!(core.update_swap_on_quit().is_none());
            });
        });
    }

    #[gpui_kit::test]
    fn the_setting_decides_until_the_user_agrees(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.updates.source = Some(direct());
                core.updates.found = Some(release("99.0.0"));
                core.update_downloaded(Ok(staged("99.0.0")), cx);
                core.change_config(|config| config.install_updates_on_quit = Some(true), cx);
                assert!(core.update_swap_on_quit().is_some());
                // Turned off again before quitting: the app is left as it is.
                core.change_config(|config| config.install_updates_on_quit = None, cx);
                assert!(core.update_swap_on_quit().is_none());
            });
        });
    }

    #[gpui_kit::test]
    fn a_cancelled_restart_does_not_reopen_tempest_later(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.updates.source = Some(direct());
                core.updates.found = Some(release("99.0.0"));
                core.update_downloaded(Ok(staged("99.0.0")), cx);
                core.updates.restarting = true;
                assert_eq!(core.update_swap_on_quit().unwrap()[8], "1", "reopened after a restart");
                core.updates.quit_cancelled();
                assert!(core.update_swap_on_quit().is_none(), "nor installed, unasked");
            });
        });
    }

    #[gpui_kit::test]
    fn restart_asked_for_during_a_download_is_not_dropped(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.updates.source = Some(direct());
                core.updates.found = Some(release("99.0.0"));
                core.updates.downloading = true;
                core.updates.agreed = true;
                core.updates.restart_when_ready = true;
                assert!(core.update_downloaded(Ok(staged("99.0.0")), cx));
                assert!(core.notice.as_deref().unwrap().contains("Restart to Update"));
                assert!(core.update_swap_on_quit().is_some());
            });
        });
    }

    #[gpui_kit::test]
    fn the_question_says_what_a_restart_does_to_sessions(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            // The harness runs without herdr-core.
            assert!(core.host.is_none());
            assert!(core.restart_consequence().contains("ends every terminal"));
        });
    }

    #[gpui_kit::test]
    fn notify_only_release_offers_pill_and_skip_without_self_update(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                // Even with install_updates_on_quit enabled, NotifyOnly never downloads or swaps.
                core.change_config(|c| c.install_updates_on_quit = Some(true), cx);
                core.checked_in_background(
                    (InstallSource::NotifyOnly, None),
                    Checked::Newer(release("99.0.0")),
                    cx,
                );
                assert!(core.updates.found.is_some(), "shown in the status bar");
                assert!(!core.updates.downloading, "never downloads on notify-only platforms");
                assert!(core.update_swap_on_quit().is_none(), "never swaps on quit");
            });
            assert!(app.render_update_pill(cx).is_some());
        });
        view.update_in(cx, |app, window, cx| app.ask_to_install(release("99.0.0"), window, cx));
        cx.simulate_prompt_answer("Skip This Version");
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert_eq!(core.updates.skipped.as_deref(), Some("99.0.0"));
            assert!(core.updates.found.is_none());
        });
    }

    #[test]
    fn long_notes_are_cut_at_a_line() {
        let notes = "line\n".repeat(400);
        let cut = shortened(&notes);
        assert!(cut.chars().count() <= NOTES_SHOWN + 2);
        assert!(cut.ends_with("line\n…"));
        assert_eq!(shortened(" short "), "short");
    }
}
