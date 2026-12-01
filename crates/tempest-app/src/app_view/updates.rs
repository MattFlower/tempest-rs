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
use tempest_core::update::{self, InstallSource, Release, Staged};

use super::AppView;

/// How long after launch the first check waits, so it never competes
/// with opening the workspaces.
const FIRST_CHECK: Duration = Duration::from_secs(60);
const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
/// How much of the release notes the question shows.
const NOTES_SHOWN: usize = 700;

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
    /// Put the update in place when Tempest quits; and then open it again.
    install_on_quit: bool,
    relaunch: bool,
    /// The release a Homebrew user was last told about.
    told_homebrew: Option<String>,
}

impl Updates {
    /// The command that replaces the app as it quits, if it is to.
    pub(super) fn swap_on_quit(&self) -> Option<Vec<String>> {
        let staged = self.ready.as_ref().filter(|_| self.install_on_quit)?;
        let (source, bundle) = self.source.as_ref()?;
        if !source.updates_itself() {
            return None;
        }
        Some(update::swap_command(
            std::process::id(),
            &staged.app,
            bundle.as_ref()?,
            update::TEAM_ID,
            self.relaunch,
        ))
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
    /// At launch, in a released build: check now and then, while the
    /// setting allows. Leftovers of an earlier update are cleared first.
    pub(super) fn watch_for_updates(&mut self, cx: &mut Context<Self>) {
        if !tempest_core::config::is_release() {
            return;
        }
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor()
                .spawn(async { std::fs::remove_dir_all(update::updates_dir()) })
                .await
                .ok();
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
        // A failed background check is not worth a word: the next one
        // may work, and "Check for Updates…" says what went wrong.
        let Checked::Newer(release) = checked else {
            return;
        };
        let version = release.version.to_string();
        if self.updates.skipped.as_deref() == Some(version.as_str()) {
            return;
        }
        if homebrew {
            if self.updates.told_homebrew.as_deref() != Some(version.as_str()) {
                self.updates.told_homebrew = Some(version.clone());
                self.notice = Some(format!(
                    "Tempest {version} is available. Tempest was installed with Homebrew: run `{}` to update it.",
                    update::BREW_UPGRADE
                ));
            }
            cx.notify();
            return;
        }
        let automatic = self.config.install_updates_on_quit == Some(true);
        self.updates.found = Some(release.clone());
        if automatic {
            // Agreed to in the settings: ready by the time Tempest quits.
            self.updates.install_on_quit = true;
            self.download_update(release, false, None, cx);
        }
        cx.notify();
    }

    /// "Check for Updates…": always says what it found.
    pub(super) fn check_for_updates_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !tempest_core::config::is_release() {
            self.notice = Some(InstallSource::Development.explanation().to_owned());
            cx.notify();
            return;
        }
        if let Some(release) = self.updates.found.clone() {
            if self.updates.downloading {
                self.notice = Some(format!(
                    "Tempest {} is being downloaded. The status bar says when it is ready.",
                    release.version
                ));
                cx.notify();
                return;
            }
            self.ask_to_install(release, window, cx);
            return;
        }
        if self.updates.checking {
            return;
        }
        self.updates.checking = true;
        self.notice = Some("Checking for updates…".to_owned());
        cx.notify();
        let known = self.updates.source.clone();
        cx.spawn_in(window, async move |this, cx| {
            let (source, checked) = cx.background_executor().spawn(async move { check(known) }).await;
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
        detail.push_str(if ready {
            "\n\nIt is downloaded and checked. Tempest restarts to install it; terminals and agents keep running in herdr-core meanwhile."
        } else {
            "\n\nIt is downloaded from GitHub and checked before it replaces this copy: its checksum, its signature by Tempest's developer, and Apple's notarisation. Tempest restarts to install it; terminals and agents keep running in herdr-core meanwhile."
        });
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
                this.notice = None;
                match (ready, answer) {
                    (true, 0) => this.restart_to_update(window, cx),
                    (true, 1) => this.updates.install_on_quit = true,
                    (false, 0) => this.download_update(release, true, Some(window), cx),
                    (false, 1) => {
                        this.updates.install_on_quit = true;
                        this.download_update(release, false, Some(window), cx);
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

    /// Download a release off the main thread, check it, and keep it to
    /// install on quit. With `restart` (which needs the window), quit as
    /// soon as it is ready and open the new version.
    fn download_update(
        &mut self,
        release: Release,
        restart: bool,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if self.updates.downloading {
            return;
        }
        self.updates.downloading = true;
        if window.is_some() {
            self.notice = Some(format!("Downloading Tempest {}…", release.version));
        }
        cx.notify();
        let work = async move {
            update::download(&release, &update::Feed::default(), &update::updates_dir())
        };
        match window {
            Some(window) => {
                cx.spawn_in(window, async move |this, cx| {
                    let staged = cx.background_executor().spawn(work).await;
                    let _ = this.update_in(cx, |this, window, cx| {
                        if this.update_downloaded(staged, true, cx) && restart {
                            this.restart_to_update(window, cx);
                        }
                    });
                })
                .detach();
            }
            None => {
                cx.spawn(async move |this, cx| {
                    let staged = cx.background_executor().spawn(work).await;
                    let _ = this.update(cx, |this, cx| this.update_downloaded(staged, false, cx));
                })
                .detach();
            }
        }
    }

    /// Keep a finished download. Whether it can be installed.
    fn update_downloaded(
        &mut self,
        staged: Result<Staged, String>,
        asked: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        self.updates.downloading = false;
        let ready = match staged {
            Ok(staged) => {
                self.updates.ready = Some(staged);
                if asked {
                    self.notice = None;
                }
                true
            }
            Err(error) => {
                self.updates.install_on_quit = false;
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
        self.updates.install_on_quit = true;
        self.updates.relaunch = true;
        self.request_quit(window, cx);
    }

    /// The status bar's word on an update, when there is one.
    pub(super) fn render_update_pill(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let found = self.updates.found.as_ref()?;
        let version = found.version.to_string();
        let ready = self.updates.ready.is_some();
        let (label, tip) = if self.updates.downloading {
            (format!("Downloading {version}"), "The update is being downloaded and checked")
        } else if ready && self.updates.install_on_quit {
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
                .disabled(self.updates.downloading)
                .tooltip(tip)
                .on_click(cx.listener(move |this, _, window, cx| {
                    if this.updates.ready.is_some() && this.updates.install_on_quit {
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
        let direct = (InstallSource::Direct, Some(PathBuf::from("/Applications/Tempest.app")));
        view.update(cx, |app, cx| {
            app.checked_in_background(direct.clone(), Checked::Newer(release("99.0.0")), cx);
            assert!(app.updates.found.is_some(), "shown in the status bar");
            assert!(!app.updates.downloading, "nothing is downloaded unasked");
            assert!(app.updates.swap_on_quit().is_none(), "and nothing replaced");
            assert!(app.render_update_pill(cx).is_some());
        });
        view.update_in(cx, |app, window, cx| app.ask_to_install(release("99.0.0"), window, cx));
        cx.simulate_prompt_answer("Skip This Version");
        cx.run_until_parked();
        view.update(cx, |app, cx| {
            assert_eq!(app.updates.skipped.as_deref(), Some("99.0.0"));
            assert!(app.updates.found.is_none());
            assert!(app.render_update_pill(cx).is_none());
            // Found again, the skipped one is not offered; a later one is.
            app.checked_in_background(direct.clone(), Checked::Newer(release("99.0.0")), cx);
            assert!(app.updates.found.is_none());
            app.checked_in_background(direct, Checked::Newer(release("99.0.1")), cx);
            assert!(app.updates.found.is_some());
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
            assert!(app.updates.swap_on_quit().is_none());
        });
    }

    #[gpui_kit::test]
    fn a_downloaded_update_is_swapped_in_on_quit_only_when_agreed(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        view.update(cx, |app, cx| {
            let bundle = PathBuf::from("/Applications/Tempest.app");
            app.updates.source = Some((InstallSource::Direct, Some(bundle)));
            app.updates.found = Some(release("99.0.0"));
            let staged = Staged {
                version: release("99.0.0").version,
                app: PathBuf::from("/c/99.0.0/unpacked/Tempest.app"),
                dir: PathBuf::from("/c/99.0.0"),
            };
            assert!(app.update_downloaded(Ok(staged), false, cx));
            assert!(app.updates.swap_on_quit().is_none(), "downloaded is not agreed");
            app.updates.install_on_quit = true;
            let command = app.updates.swap_on_quit().unwrap();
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
            assert!(app.updates.swap_on_quit().is_none());
            // A failed download says why and installs nothing.
            app.updates.source =
                Some((InstallSource::Direct, Some(PathBuf::from("/A/Tempest.app"))));
            app.updates.ready = None;
            assert!(!app.update_downloaded(Err("it is signed by team X".into()), false, cx));
            assert!(app.notice.as_deref().unwrap().contains("signed by team X"));
            assert!(app.updates.swap_on_quit().is_none());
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
