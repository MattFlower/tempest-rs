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
use gpui_kit::{AnyElement, Context, Window};
use tempest_core::config::SessionsOnQuit;
use tempest_core::update::{self, InstallSource, Release, Staged};

use super::AppView;

/// How long after launch the first check waits, so it never competes
/// with opening the workspaces.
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
    if !matches!(source.0, InstallSource::Direct | InstallSource::Homebrew) {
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

impl AppView {
    fn installs_updates_automatically(&self) -> bool {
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
        if self.installs_updates_automatically() {
            // Agreed to in the settings: ready by the time Tempest quits.
            self.download_update(release, None, cx);
        }
        cx.notify();
    }

    /// The update settings changed: start what they now ask for.
    pub(super) fn update_settings_changed(&mut self, cx: &mut Context<Self>) {
        let wanted = self.installs_updates_automatically()
            && self.updates.ready.is_none()
            && !self.updates.downloading;
        if let Some(release) = self.updates.found.clone().filter(|_| wanted) {
            self.download_update(release, None, cx);
        }
    }

    /// "Check for Updates…": always says what it found.
    pub(super) fn check_for_updates_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !tempest_core::config::is_release() {
            self.notice = Some(InstallSource::Development.explanation().to_owned());
            cx.notify();
            return;
        }
        if let Some(found) = &self.updates.found {
            if self.updates.downloading {
                self.notice = Some(format!(
                    "Tempest {} is being downloaded. The status bar says when it is ready.",
                    found.version
                ));
                cx.notify();
                return;
            }
            if self.updates.ready.is_some() {
                self.ask_to_install(found.clone(), window, cx);
                return;
            }
        }
        self.notice = Some(CHECKING.to_owned());
        cx.notify();
        if self.updates.checking {
            // The background check under way answers.
            return;
        }
        self.updates.checking = true;
        let known = self.updates.source.clone();
        cx.spawn_in(window, async move |this, cx| {
            let (source, checked) =
                cx.background_executor().spawn(async move { check(known) }).await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.updates.checking = false;
                let homebrew = source.0 == InstallSource::Homebrew;
                this.updates.source = Some(source);
                let current = update::current_version();
                this.notice = match checked {
                    Checked::NotHere(source) => Some(source.explanation().to_owned()),
                    Checked::Failed(error) => Some(format!("Could not check for updates: {error}")),
                    Checked::UpToDate => Some(format!("Tempest {current} is the latest version.")),
                    Checked::Newer(release) if homebrew => Some(format!(
                        "Tempest {} is available (you have {current}). Tempest was installed with Homebrew: run `{}` to update it.",
                        release.version,
                        update::BREW_UPGRADE
                    )),
                    Checked::Newer(release) => {
                        this.updates.found = Some(release.clone());
                        this.ask_to_install(release, window, cx);
                        None
                    }
                };
                cx.notify();
            });
        })
        .detach();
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

    /// Ask whether to install a release, and do what the answer says.
    pub(super) fn ask_to_install(
        &mut self,
        release: Release,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ready =
            self.updates.ready.as_ref().is_some_and(|staged| staged.version == release.version);
        let mut detail = format!("You have {}.", update::current_version());
        let notes = shortened(&release.notes);
        if !notes.is_empty() {
            detail.push_str("\n\n");
            detail.push_str(&notes);
        }
        detail.push_str("\n\n");
        detail.push_str(if ready {
            "It is downloaded and checked. Tempest restarts to install it."
        } else {
            "It is downloaded from GitHub and checked before it replaces this copy: its checksum, its signature by Tempest's developer, and Apple's notarisation. Tempest restarts to install it."
        });
        detail.push(' ');
        detail.push_str(self.restart_consequence());
        let title = format!("Tempest {} is available", release.version);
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
                    (true, 1) => this.updates.agreed = true,
                    (false, 0) => {
                        this.updates.agreed = true;
                        if this.updates.downloading {
                            this.updates.restart_when_ready = true;
                        } else {
                            this.download_update(release, Some(window), cx);
                        }
                    }
                    (false, 1) => {
                        this.updates.agreed = true;
                        this.download_update(release, None, cx);
                    }
                    (false, 2) => {
                        this.updates.skipped = Some(release.version.to_string());
                        this.updates.found = None;
                        this.save_layout(cx);
                    }
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Download a release off the main thread, check it, and keep it for
    /// the quit. Given the window, quit as soon as it is ready and open
    /// the new version.
    fn download_update(
        &mut self,
        release: Release,
        restart_in: Option<&mut Window>,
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
        match restart_in {
            Some(window) => {
                cx.spawn_in(window, async move |this, cx| {
                    let staged = cx.background_executor().spawn(work).await;
                    let _ = this.update_in(cx, |this, window, cx| {
                        if this.update_downloaded(staged, cx) {
                            this.restart_to_update(window, cx);
                        }
                    });
                })
                .detach();
            }
            None => {
                cx.spawn(async move |this, cx| {
                    let staged = cx.background_executor().spawn(work).await;
                    let _ = this.update(cx, |this, cx| this.update_downloaded(staged, cx));
                })
                .detach();
            }
        }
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

    /// Quit, put the downloaded update in place, and open it.
    fn restart_to_update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.updates.ready.is_none() {
            return;
        }
        self.updates.restarting = true;
        self.request_quit(window, cx);
    }

    /// The status bar's word on an update, when there is one.
    pub(super) fn render_update_pill(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let found = self.updates.found.as_ref()?;
        let version = found.version.to_string();
        let goes_in_on_quit = self.updates.installs_on_quit(self.installs_updates_automatically());
        let (label, tip) = if self.updates.downloading {
            (format!("Downloading {version}"), "The update is being downloaded and checked")
        } else if goes_in_on_quit {
            (format!("Restart to Update to {version}"), "Installed when Tempest quits, or now")
        } else if self.updates.ready.is_some() {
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
                .disabled(self.updates.downloading)
                .tooltip(tip)
                .on_click(cx.listener(move |this, _, window, cx| {
                    let automatic = this.installs_updates_automatically();
                    if this.updates.installs_on_quit(automatic) {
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
        view.read_with(cx, |app, _| {
            assert_eq!(app.notice.as_deref(), Some(InstallSource::Development.explanation()));
            assert!(app.updates.found.is_none());
        });
    }

    #[gpui_kit::test]
    fn a_release_found_in_the_background_is_offered_and_can_be_skipped(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        view.update(cx, |app, cx| {
            app.notice = Some("herdr-core did not start".to_owned());
            app.checked_in_background(direct(), Checked::Newer(release("99.0.0")), cx);
            assert!(app.updates.found.is_some(), "shown in the status bar");
            assert!(!app.updates.downloading, "nothing is downloaded unasked");
            assert!(app.update_swap_on_quit().is_none(), "and nothing replaced");
            assert!(app.render_update_pill(cx).is_some());
        });
        view.update_in(cx, |app, window, cx| app.ask_to_install(release("99.0.0"), window, cx));
        cx.simulate_prompt_answer("Skip This Version");
        cx.run_until_parked();
        view.update(cx, |app, cx| {
            assert_eq!(app.notice.as_deref(), Some("herdr-core did not start"), "left alone");
            assert_eq!(app.updates.skipped.as_deref(), Some("99.0.0"));
            assert!(app.updates.found.is_none());
            assert!(app.render_update_pill(cx).is_none());
            // Found again, the skipped one is not offered; a later one is.
            app.checked_in_background(direct(), Checked::Newer(release("99.0.0")), cx);
            assert!(app.updates.found.is_none());
            app.checked_in_background(direct(), Checked::Newer(release("99.0.1")), cx);
            assert!(app.updates.found.is_some());
        });
    }

    #[gpui_kit::test]
    fn a_check_already_under_way_answers_the_user(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        view.update(cx, |app, cx| {
            app.notice = Some(CHECKING.to_owned());
            app.checked_in_background(direct(), Checked::UpToDate, cx);
            assert!(app.notice.as_deref().unwrap().ends_with("is the latest version."));
            app.notice = Some(CHECKING.to_owned());
            app.checked_in_background(direct(), Checked::Failed("GitHub said: no".into()), cx);
            assert_eq!(app.notice.as_deref(), Some("Could not check for updates: GitHub said: no"));
            // Unasked, a failure says nothing.
            app.notice = None;
            app.checked_in_background(direct(), Checked::Failed("offline".into()), cx);
            assert_eq!(app.notice, None);
        });
    }

    #[gpui_kit::test]
    fn homebrew_is_told_to_use_brew(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        view.update(cx, |app, cx| {
            let homebrew =
                (InstallSource::Homebrew, Some(PathBuf::from("/Applications/Tempest.app")));
            app.checked_in_background(homebrew, Checked::Newer(release("99.0.0")), cx);
            assert!(app.notice.as_deref().unwrap().contains("brew upgrade --cask tempest"));
            assert!(app.updates.found.is_none(), "nothing to install from here");
            assert!(app.update_swap_on_quit().is_none());
        });
    }

    #[gpui_kit::test]
    fn a_downloaded_update_is_swapped_in_on_quit_only_when_agreed(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        view.update(cx, |app, cx| {
            app.updates.source = Some(direct());
            app.updates.found = Some(release("99.0.0"));
            assert!(app.update_downloaded(Ok(staged("99.0.0")), cx));
            assert!(app.update_swap_on_quit().is_none(), "downloaded is not agreed");
            app.updates.agreed = true;
            let command = app.update_swap_on_quit().unwrap();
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
            app.updates.source =
                Some((InstallSource::Homebrew, Some(PathBuf::from("/Applications/Tempest.app"))));
            assert!(app.update_swap_on_quit().is_none());
            // A failed download says why and installs nothing.
            app.updates.source = Some(direct());
            app.updates.ready = None;
            assert!(!app.update_downloaded(Err("it is signed by team X".into()), cx));
            assert!(app.notice.as_deref().unwrap().contains("signed by team X"));
            assert!(!app.updates.agreed);
            assert!(app.update_swap_on_quit().is_none());
        });
    }

    #[gpui_kit::test]
    fn the_setting_decides_until_the_user_agrees(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        view.update(cx, |app, cx| {
            app.updates.source = Some(direct());
            app.updates.found = Some(release("99.0.0"));
            app.update_downloaded(Ok(staged("99.0.0")), cx);
            app.change_config(|config| config.install_updates_on_quit = Some(true), cx);
            assert!(app.update_swap_on_quit().is_some());
            // Turned off again before quitting: the app is left as it is.
            app.change_config(|config| config.install_updates_on_quit = None, cx);
            assert!(app.update_swap_on_quit().is_none());
        });
    }

    #[gpui_kit::test]
    fn a_cancelled_restart_does_not_reopen_tempest_later(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        view.update(cx, |app, cx| {
            app.updates.source = Some(direct());
            app.updates.found = Some(release("99.0.0"));
            app.update_downloaded(Ok(staged("99.0.0")), cx);
            app.updates.restarting = true;
            assert_eq!(app.update_swap_on_quit().unwrap()[8], "1", "reopened after a restart");
            app.updates.quit_cancelled();
            assert!(app.update_swap_on_quit().is_none(), "nor installed, unasked");
        });
    }

    #[gpui_kit::test]
    fn restart_asked_for_during_a_download_is_not_dropped(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        view.update(cx, |app, cx| {
            app.updates.source = Some(direct());
            app.updates.found = Some(release("99.0.0"));
            app.updates.downloading = true;
            app.updates.agreed = true;
            app.updates.restart_when_ready = true;
            assert!(app.update_downloaded(Ok(staged("99.0.0")), cx));
            assert!(app.notice.as_deref().unwrap().contains("Restart to Update"));
            assert!(app.update_swap_on_quit().is_some());
        });
    }

    #[gpui_kit::test]
    fn the_question_says_what_a_restart_does_to_sessions(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        view.read_with(cx, |app, _| {
            // The harness runs without herdr-core.
            assert!(app.host.is_none());
            assert!(app.restart_consequence().contains("ends every terminal"));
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
