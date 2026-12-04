//! herdr-core (`hc`) is something Tempest depends on rather than carries:
//! one copy on the machine, shared with whatever else uses it, each user of
//! it in a session of its own. When it is not there, Tempest offers to
//! install it the way its makers say to.

use std::time::Duration;

use gpui_kit::gpui::{Context, Window};
use tempest_core::config::PathResolver;

use super::AppView;

/// herdr-core's own installer, as its install script's first lines give it.
pub(super) const INSTALL_ADDRESS: &str = "https://releases.herdr.dev/core/install.sh";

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
        if self.core.read(cx).host.is_some() {
            self.notice = Some("herdr-core is installed and running.".to_owned());
            cx.notify();
            return;
        }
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
        cx.spawn_in(window, async move |this, cx| {
            if answer.await != Ok(0) {
                let _ = this.update(cx, |this, cx| {
                    this.core.update(cx, |core, cx| {
                        core.core_install_declined = true;
                        core.save_layout(cx);
                    });
                });
                return;
            }
            let _ = this.update(cx, |this, cx| {
                this.notice = Some("Installing herdr-core…".to_owned());
                cx.notify();
            });
            let installed = cx.background_executor().spawn(async { install() }).await;
            let _ = this.update(cx, |this, cx| {
                this.notice = Some(match installed {
                    // Terminals already open live in this process; the
                    // next launch starts them all in herdr-core.
                    Ok(()) => {
                        this.core.update(cx, |core, cx| {
                            core.core_install_declined = false;
                            core.save_layout(cx);
                        });
                        "herdr-core is installed. Quit and reopen Tempest to use it: terminals opened from then on keep running when Tempest quits."
                            .to_owned()
                    }
                    Err(error) => format!("herdr-core was not installed: {error}"),
                });
                cx.notify();
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
