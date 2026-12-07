//! herdr-core (`hc`) is something Tempest depends on rather than carries:
//! one copy on the machine, shared with whatever else uses it, each user of
//! it in a session of its own. When it is not there, Tempest offers to
//! install it the way its makers say to.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use gpui_kit::gpui::{Context, Window};
use tempest_core::config::PathResolver;

use super::AppView;

/// herdr-core's own installer, as its install script's first lines give it.
pub(super) const INSTALL_ADDRESS: &str = "https://releases.herdr.dev/core/install.sh";

const INSTALLED_NOTICE: &str = "herdr-core is installed. Quit and reopen Tempest to use it: terminals opened from then on keep running when Tempest quits.";

static NEXT_PROMPT_ID: AtomicU64 = AtomicU64::new(1);

/// Shared lifecycle state of an in-app herdr-core installation across all windows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum CoreInstallState {
    #[default]
    Idle,
    /// A confirmation sheet is currently open in one window.
    Prompting { id: u64, window_id: String },
    /// The installer script is running in the background.
    Installing,
    /// Installation succeeded in this process; the next launch will use `hc`.
    InstalledAwaitingRestart,
}

/// What is run to install it. The script is fetched whole before any of
/// it runs: piped straight into a shell, a download cut short would run
/// half of it.
fn install_line() -> String {
    format!(
        "t=$(mktemp) && curl -fsSL {INSTALL_ADDRESS} -o \"$t\" && sh \"$t\"; s=$?; rm -f \"$t\"; exit $s"
    )
}

/// What the user is told will be run.
fn shown_command() -> String {
    format!("curl -fsSL {INSTALL_ADDRESS} | sh")
}

fn install() -> Result<(), String> {
    let command = ["/bin/sh".to_owned(), "-c".to_owned(), install_line()];
    let ran = tempest_core::process::run_with_timeout(
        &command,
        None,
        None,
        None,
        Duration::from_secs(300),
    )
    .ok_or_else(|| "The installer could not be started".to_owned())?;
    if ran.timed_out {
        return Err("The installer took too long".to_owned());
    }
    if ran.exit_code != Some(0) {
        let said = if ran.stderr.trim().is_empty() { ran.stdout } else { ran.stderr };
        let last = said.lines().rev().find(|line| !line.trim().is_empty()).unwrap_or_default();
        return Err(if last.is_empty() {
            "The installer failed".to_owned()
        } else {
            last.trim().to_owned()
        });
    }
    // Where it says it puts itself, or anywhere the login shell finds it.
    let installed = tempest_core::config::home_dir().join(".local/bin/hc").exists()
        || PathResolver::default().resolve("hc", None).is_ok();
    if installed { Ok(()) } else { Err("The installer ran, but hc is still not found".to_owned()) }
}

impl AppView {
    /// At launch, when herdr-core is not on this machine: offer to
    /// install it, once. Declined, the offer is not made again; "Install
    /// herdr-core…" in the command palette makes it at any time.
    pub(super) fn offer_core_install(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.core.read(cx).core_install_declined {
            self.notice = Some(
                "herdr-core (hc) is not installed, so terminals and agents end when Tempest quits and SSH hosts are not available. “Install herdr-core…” in the command palette installs it."
                    .to_owned(),
            );
            return;
        }
        self.ask_core_install(window, cx);
    }

    /// Ask, then install. Also what the palette's command does.
    pub(super) fn ask_core_install(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (running, state) = {
            let core = self.core.read(cx);
            (core.host.is_some(), core.core_install.clone())
        };
        if running {
            self.notice = Some("herdr-core is installed and running.".to_owned());
            cx.notify();
            return;
        }
        match state {
            CoreInstallState::Prompting { .. } => {
                return;
            }
            CoreInstallState::Installing => {
                self.notice = None;
                self.core.update(cx, |core, cx| {
                    core.notice = Some("Installing herdr-core…".to_owned());
                    cx.notify();
                });
                cx.notify();
                return;
            }
            CoreInstallState::InstalledAwaitingRestart => {
                self.notice = None;
                self.core.update(cx, |core, cx| {
                    core.notice = Some(INSTALLED_NOTICE.to_owned());
                    cx.notify();
                });
                cx.notify();
                return;
            }
            CoreInstallState::Idle => {}
        }
        let prompt_id = NEXT_PROMPT_ID.fetch_add(1, Ordering::Relaxed);
        let window_id = self.window_id.clone();
        self.core.update(cx, |core, _| {
            core.core_install = CoreInstallState::Prompting { id: prompt_id, window_id };
        });
        let detail = format!(
            "Tempest uses herdr-core (hc) to keep terminals and agents running when it quits, and to reach other machines over ssh. It is not on this Mac. Without it everything still works, but terminals end with the app.\n\nInstalling runs herdr-core's own installer, which puts it in ~/.local/bin:\n\n{}",
            shown_command()
        );
        let answer = window.prompt(
            gpui_kit::PromptLevel::Info,
            "Install herdr-core?",
            Some(&detail),
            &["Install", "Not Now"],
            cx,
        );
        // Clear any local notice in this window so the shared progress/result
        // notice on AppCore is visible here as well as in other windows.
        self.notice = None;
        cx.notify();
        self.core.update(cx, |_, cx| {
            Self::spawn_core_install_response(cx, prompt_id, answer);
        });
    }

    fn spawn_core_install_response<E: 'static>(
        cx: &mut Context<super::core::AppCore>,
        prompt_id: u64,
        answer: impl std::future::Future<Output = Result<usize, E>> + 'static,
    ) {
        cx.spawn(async move |core, cx| match answer.await {
            Ok(0) => {
                let started = core
                    .update(cx, |core, cx| {
                        if !matches!(
                            core.core_install,
                            CoreInstallState::Prompting { id, .. } if id == prompt_id
                        ) {
                            return false;
                        }
                        core.core_install = CoreInstallState::Installing;
                        core.notice = Some("Installing herdr-core…".to_owned());
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !started {
                    return;
                }
                let installed = cx.background_executor().spawn(async { install() }).await;
                let _ = core.update(cx, |core, cx| {
                    match installed {
                        // Terminals already open live in this process; the
                        // next launch starts them all in herdr-core.
                        Ok(()) => {
                            core.core_install = CoreInstallState::InstalledAwaitingRestart;
                            core.core_install_declined = false;
                            core.save_layout(cx);
                            core.notice = Some(INSTALLED_NOTICE.to_owned());
                        }
                        Err(error) => {
                            core.core_install = CoreInstallState::Idle;
                            core.notice = Some(format!("herdr-core was not installed: {error}"));
                        }
                    }
                    cx.notify();
                });
            }
            Ok(1) => {
                let _ = core.update(cx, |core, cx| {
                    if matches!(
                        core.core_install,
                        CoreInstallState::Prompting { id, .. } if id == prompt_id
                    ) {
                        core.core_install = CoreInstallState::Idle;
                        core.core_install_declined = true;
                        core.save_layout(cx);
                    }
                });
            }
            _ => {
                // Prompt cancelled (e.g. window closed before answering):
                // release the reservation without suppressing future startup offers.
                let _ = core.update(cx, |core, _| {
                    if matches!(
                        core.core_install,
                        CoreInstallState::Prompting { id, .. } if id == prompt_id
                    ) {
                        core.core_install = CoreInstallState::Idle;
                    }
                });
            }
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::AppContext as _;

    use super::*;
    use crate::app_view::test_support::{app_on_repo, eventually};

    #[test]
    fn the_installer_is_fetched_whole_before_it_runs() {
        let line = install_line();
        assert!(line.contains("curl -fsSL https://releases.herdr.dev/core/install.sh -o"));
        assert!(!line.contains("| sh"), "{line}");
        // A download that fails runs nothing and is the line's failure.
        let failing = line.replace(INSTALL_ADDRESS, "file:///nowhere/install.sh");
        let ran = std::process::Command::new("/bin/sh").arg("-c").arg(&failing).output().unwrap();
        assert!(!ran.status.success());
        assert_eq!(shown_command(), "curl -fsSL https://releases.herdr.dev/core/install.sh | sh");
    }

    #[gpui_kit::test]
    fn declining_install_records_choice_and_suppresses_repeat_prompt(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let (_scratch, view, cx) = app_on_repo(cx);
        view.update_in(cx, |app, window, cx| app.offer_core_install(window, cx));
        eventually(cx, "install prompt is shown", |cx| cx.has_pending_prompt());
        let (title, detail) = cx.pending_prompt().unwrap();
        assert_eq!(title, "Install herdr-core?");
        assert!(detail.contains(INSTALL_ADDRESS));

        cx.simulate_prompt_answer("Not Now");
        eventually(cx, "decline is recorded and state returns to idle", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                core.core_install_declined && core.core_install == CoreInstallState::Idle
            })
        });

        // A second startup offer shows a notice rather than prompting again.
        view.update_in(cx, |app, window, cx| app.offer_core_install(window, cx));
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt());
        view.read_with(cx, |app, _| {
            assert!(
                app.notice.as_deref().is_some_and(|n| n.contains("Install herdr-core…")),
                "expected notice mentioning palette command, got {:?}",
                app.notice
            );
        });
    }

    #[gpui_kit::test]
    fn two_windows_share_prompt_reservation_cancellation_and_install_notices(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let (_scratch, view1, cx) = app_on_repo(cx);
        view1.update_in(cx, |app, window, cx| app.run_command("window.new", window, cx));
        let core = view1.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "second window opened", |cx| {
            core.read_with(cx, |core, _| core.windows.len() == 2)
        });
        let (handle1, handle2, view2) = core.read_with(cx, |core, _| {
            (
                core.windows[0].handle,
                core.windows[1].handle,
                core.windows[1].view.upgrade().unwrap(),
            )
        });

        // Window 1 opens the install sheet; Window 2 must not open a second one.
        let _ = cx.update_window(handle1, |_, window, cx| {
            view1.update(cx, |app, cx| app.ask_core_install(window, cx));
        });
        eventually(cx, "window 1 prompt is pending", |cx| cx.has_pending_prompt());
        assert!(matches!(
            core.read_with(cx, |core, _| core.core_install.clone()),
            CoreInstallState::Prompting { .. }
        ));

        let _ = cx.update_window(handle2, |_, window, cx| {
            view2.update(cx, |app, cx| app.ask_core_install(window, cx));
        });
        cx.run_until_parked();
        assert!(matches!(
            core.read_with(cx, |core, _| core.core_install.clone()),
            CoreInstallState::Prompting { .. }
        ));

        // Closing Window 1 before answering releases the prompt reservation without
        // recording Not Now.
        let _ = cx.update_window(handle1, |_, window, cx| {
            view1.update(cx, |app, cx| app.run_command("window.close", window, cx));
        });
        eventually(cx, "prompt reservation released without decline", |cx| {
            core.read_with(cx, |core, _| {
                core.core_install == CoreInstallState::Idle && !core.core_install_declined
            })
        });
        // Drain the orphaned test-platform prompt from Window 1; because its prompt_id
        // is stale, answering it must not record decline either.
        if cx.has_pending_prompt() {
            cx.simulate_prompt_answer("Not Now");
            cx.run_until_parked();
        }
        assert!(!core.read_with(cx, |core, _| core.core_install_declined));

        // A cancelled prompt (Err) also releases the reservation without
        // recording decline.
        core.update(cx, |core, cx| {
            core.core_install =
                CoreInstallState::Prompting { id: 99_999, window_id: "win-dropped".to_owned() };
            AppView::spawn_core_install_response(cx, 99_999, async { Err::<usize, ()>(()) });
        });
        eventually(cx, "cancelled prompt sender releases reservation without decline", |cx| {
            core.read_with(cx, |core, _| {
                core.core_install == CoreInstallState::Idle && !core.core_install_declined
            })
        });

        // While installing, asking in Window 2 shows the shared progress notice and
        // never opens a second prompt; when core updates notice on completion, Window 2
        // sees the final notice instead of a stale local one.
        core.update(cx, |core, _| {
            core.core_install = CoreInstallState::Installing;
        });
        let _ = cx.update_window(handle2, |_, window, cx| {
            view2.update(cx, |app, cx| app.ask_core_install(window, cx));
        });
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt());
        assert_eq!(view2.read_with(cx, |app, _| app.notice.clone()), None);
        assert_eq!(
            core.read_with(cx, |core, _| core.notice.clone()).as_deref(),
            Some("Installing herdr-core…")
        );

        // Once installed and awaiting restart, asking again reports the restart notice
        // instead of prompting or re-running the installer.
        core.update(cx, |core, cx| {
            core.core_install = CoreInstallState::InstalledAwaitingRestart;
            core.notice = None;
            cx.notify();
        });
        let _ = cx.update_window(handle2, |_, window, cx| {
            view2.update(cx, |app, cx| app.ask_core_install(window, cx));
        });
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt());
        assert_eq!(
            core.read_with(cx, |core, _| core.notice.clone()).as_deref(),
            Some(INSTALLED_NOTICE)
        );
    }
}
