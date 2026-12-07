//! Tempest.
//!
//! ```text
//! tempest-app                      the application
//! tempest-app --bench-echo         terminal benchmarks; see bench.rs
//! tempest-app --bench-cat FILE
//! tempest-app --background N
//! ```

mod app_view;
mod bench;
mod terminal_view;

pub(crate) use tempest_browser::{browser_server, browser_view};
pub(crate) use tempest_editor::editor_view;
pub(crate) use tempest_host_fs as host_fs;
pub(crate) use tempest_panels::{
    change_review_view, fan_out_view, palette, scheduled_work_view, session_manager_view,
    session_panel, worktree_manager_view,
};
pub(crate) use tempest_pr_review::pr_review_view;
pub(crate) use tempest_ui::{
    ai_context_view, assets, diff_comments_ui, history_view, lsp, native, theme,
};
pub(crate) use tempest_vcs_ui::{jj_view, vcs_view};

use std::time::Duration;

use gpui_kit::{Action, App, AppContext, KeyBinding, Menu, MenuItem, actions};
use tempest_core::commands::{COMMANDS, CommandCategory};

actions!(tempest, [Quit]);

/// A menu item that runs one of Tempest's commands, by its id.
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = tempest, no_json)]
struct RunCommand(&'static str);

/// The menu bar: the commands this build can run, grouped as the palette
/// groups them. Shortcuts are not shown beside the items yet: they live in
/// Tempest's own keymap, which the system menu does not read.
fn menus() -> Vec<Menu> {
    let group = |name: &'static str, categories: &[CommandCategory]| Menu {
        name: name.into(),
        items: COMMANDS
            .iter()
            .filter(|command| categories.contains(&command.category))
            .filter(|command| {
                !matches!(command.id, "about" | "check-for-updates" | "window.new" | "window.close")
            })
            .filter(|command| app_view::AVAILABLE_COMMANDS.contains(&command.id))
            .map(|command| MenuItem::action(command.label, RunCommand(command.id)))
            .collect(),
        disabled: false,
    };
    let mut app = group("Tempest", &[CommandCategory::App, CommandCategory::Palette]);
    let mut top: Vec<MenuItem> = ["about", "check-for-updates"]
        .into_iter()
        .filter_map(|id| {
            tempest_core::commands::get_command(id)
                .filter(|command| app_view::AVAILABLE_COMMANDS.contains(&command.id))
        })
        .map(|command| MenuItem::action(command.label, RunCommand(command.id)))
        .collect();
    if !top.is_empty() {
        top.push(MenuItem::separator());
        app.items.splice(0..0, top);
    }
    app.items.extend([MenuItem::separator(), MenuItem::action("Quit Tempest", Quit)]);
    let file = Menu {
        name: "File".into(),
        items: ["window.new", "window.close"]
            .into_iter()
            .filter_map(|id| {
                tempest_core::commands::get_command(id)
                    .filter(|command| app_view::AVAILABLE_COMMANDS.contains(&command.id))
            })
            .map(|command| MenuItem::action(command.label, RunCommand(command.id)))
            .collect(),
        disabled: false,
    };
    let rest = [
        file,
        group("Tabs", &[CommandCategory::Tabs]),
        group("Panes", &[CommandCategory::Panes]),
        group("Editor", &[CommandCategory::Editor]),
        group("View", &[CommandCategory::View]),
        group(
            "Repository",
            &[CommandCategory::Repo, CommandCategory::Worktree, CommandCategory::Github],
        ),
        group("Help", &[CommandCategory::Help]),
    ];
    std::iter::once(app).chain(rest.into_iter().filter(|menu| !menu.items.is_empty())).collect()
}

/// A development aid's delay in seconds, if it is one: a negative or
/// endless number would panic in `Duration`.
fn smoke_delay(seconds: &str) -> Option<Duration> {
    Duration::try_from_secs_f64(seconds.trim().parse().ok()?).ok()
}

/// Wire the system menu's `RunCommand` action into the active application window
/// (or open a new window when `window.new` is invoked).
fn register_command_action(core: gpui_kit::Entity<app_view::AppCore>, cx: &mut App) {
    cx.on_action(move |command: &RunCommand, cx| {
        let (id, core) = (command.0, core.clone());
        cx.defer(move |cx| {
            core.update(cx, |core, cx| core.run_command_in_active_window(id, cx));
        });
    });
}

/// Quit: ⌘Q on macOS, Ctrl+Q elsewhere (where a terminal keeps Ctrl+Q for
/// its program).
const QUIT_KEYS: &str = if cfg!(target_os = "macos") { "cmd-q" } else { "ctrl-q" };

fn main() {
    let mut bench_mode = None;
    let mut background = 0;
    let mut raw = std::env::args().skip(1);
    while let Some(arg) = raw.next() {
        match arg.as_str() {
            "--bench-echo" => bench_mode = Some(bench::Mode::BenchEcho),
            "--bench-cat" => {
                let file = raw.next().expect("--bench-cat needs a file");
                bench_mode = Some(bench::Mode::BenchCat(file));
            }
            "--background" => {
                background =
                    raw.next().and_then(|n| n.parse().ok()).expect("--background needs a count");
            }
            other => {
                eprintln!("unknown argument {other}");
                std::process::exit(2);
            }
        }
    }
    if let Some(mode) = bench_mode {
        return bench::run(bench::Args { mode, background });
    }

    // Ready by the time the first terminal asks which font to draw in.
    native::prefetch_system_monospace_family();
    gpui_kit::application().with_assets(assets::AppAssets).run(|cx: &mut App| {
        gpui_kit::init(cx);
        // Who the desktop's notifications are from (Linux; a bundle says so on macOS).
        cx.set_app_identity(tempest_core::config::app_id(), tempest_core::config::app_name());
        // The theme the settings ask for, known before the first frame so
        // that the window does not come up in the other one. (A small file,
        // read once at startup.) Without this the component library
        // follows the system.
        let paths = tempest_core::config::Paths::from_env();
        let config = tempest_core::config::AppConfig::load(&paths);
        theme::set_light(config.theme == Some(tempest_core::config::Theme::Light), cx);
        // Everything but quitting goes through Tempest's own keymap; see AppView::on_key.
        cx.bind_keys([KeyBinding::new(QUIT_KEYS, Quit, None)]);
        // And a browser pane's own keys, which apply only inside one.
        cx.bind_keys(browser_view::key_bindings());
        // And a terminal's: Tab is the program's, not a move to the next
        // control, and off macOS Ctrl+Q is too. After Quit: a binding with
        // no context ties with one in a context, and the later one wins.
        cx.bind_keys(terminal_view::key_bindings());
        // And the About modal's: Tab stays inside the dialog.
        cx.bind_keys(app_view::about_key_bindings());
        cx.set_menus(menus());

        let core = cx.new(|cx| app_view::AppCore::new_unloaded(paths.clone(), true, cx));

        // A menu item's action reaches these while the window is being
        // updated, when the window cannot be updated again: the work waits
        // for that update to end.
        let quit_core = core.clone();
        cx.on_action(move |_: &Quit, cx| {
            let quit_core = quit_core.clone();
            cx.defer(move |cx| {
                quit_core.update(cx, |core, cx| core.request_quit_from_menu(cx));
            });
        });
        // A click on one of Tempest's banners brings the owning window and tab forward.
        let notify_core = core.clone();
        cx.on_system_notification_response(move |response, cx| {
            let terminal_id =
                tempest_core::attention::notification_terminal(&response.tag).map(str::to_owned);
            notify_core
                .update(cx, |core, cx| core.focus_terminal_from_notification(terminal_id, cx));
        });
        // Asked once per install, before any banner: one posted while the
        // question is open is never shown.
        native::request_notification_permission();
        // Reopened: the banner that said sessions were left running when
        // Tempest last quit has done its job.
        native::withdraw_notification(native::SESSIONS_KEPT_NOTIFICATION, cx);
        register_command_action(core.clone(), cx);

        // Load session state and workspaces ONCE on the background executor (zero
        // disk I/O on the main thread), then open Window 1 directly on its saved
        // frame/display and finish restoring all remaining windows.
        let startup_paths = paths.clone();
        cx.spawn(async move |cx| {
            let loaded = cx
                .background_executor()
                .spawn(async move { app_view::load(startup_paths, true) })
                .await;
            cx.update(|cx| {
                let first = loaded.session.windows().first();
                let options = app_view::window_options_for_saved(
                    first.and_then(|w| w.frame.as_ref()),
                    first.and_then(|w| w.display_uuid.as_deref()),
                    cx,
                );
                let (_, smoke_view) = gpui_kit::open_window(options, cx, |window, cx| {
                    window.set_window_title("Tempest");
                    cx.new(|cx| {
                        app_view::AppView::with_core(
                            core.clone(),
                            app_view::WindowInit::initial(),
                            window,
                            cx,
                        )
                    })
                })
                .expect("open window");
                core.update(cx, |core, cx| core.finish_loading(loaded, cx));

                // Smoke tests run the app beside whatever the user is doing, and must
                // not take the keyboard from them: TEMPEST_NO_ACTIVATE=1.
                if std::env::var_os("TEMPEST_NO_ACTIVATE").is_none() {
                    cx.activate(true);
                } else if std::env::var_os("TEMPEST_SMOKE_FRONT").is_some() {
                    // A window macOS counts as hidden is never drawn, so a
                    // screenshot of it shows its first frame. This brings it in
                    // front for the length of the run, still without the keyboard.
                    native::show_windows_without_focus();
                }
                // Development aid: TEMPEST_SMOKE_NOTIFY=seconds posts a notification
                // about a terminal tab that long after startup, to click.
                if let Some(delay) =
                    std::env::var("TEMPEST_SMOKE_NOTIFY").ok().and_then(|s| smoke_delay(&s))
                {
                    let view = smoke_view.clone();
                    cx.spawn(async move |cx| {
                        cx.background_executor().timer(delay).await;
                        view.update(cx, |view, cx| view.post_smoke_notification(cx));
                    })
                    .detach();
                }
                // Development aid: TEMPEST_SMOKE_CLOSE=seconds presses the window's
                // close button that long after startup, to see what closing it does.
                if let Some(delay) =
                    std::env::var("TEMPEST_SMOKE_CLOSE").ok().and_then(|s| smoke_delay(&s))
                {
                    cx.spawn(async move |cx| {
                        cx.background_executor().timer(delay).await;
                        // On the main thread, between updates: AppKit asks the
                        // window whether to close, and that updates the app.
                        native::press_close_buttons();
                    })
                    .detach();
                }
            });
        })
        .detach();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smoke_delays_are_seconds_that_a_duration_can_hold() {
        assert_eq!(smoke_delay("1.5"), Some(Duration::from_millis(1500)));
        assert_eq!(smoke_delay(" 0 "), Some(Duration::ZERO));
        for bad in ["-1", "inf", "NaN", "1e300", "soon", ""] {
            assert_eq!(smoke_delay(bad), None, "{bad}");
        }
    }

    #[test]
    fn about_and_check_for_updates_are_at_the_top_of_the_application_menu() {
        let bar = menus();
        let app = &bar[0];
        assert_eq!(app.name.as_ref(), "Tempest");
        assert!(matches!(
            &app.items[0],
            MenuItem::Action { name, action, .. }
                if name.as_ref() == "About Tempest" && action.partial_eq(&RunCommand("about"))
        ));
        assert!(matches!(
            &app.items[1],
            MenuItem::Action { name, action, .. }
                if name.as_ref() == "Check for Updates…"
                    && action.partial_eq(&RunCommand("check-for-updates"))
        ));
        assert!(matches!(app.items[2], MenuItem::Separator));
        let about_count = app
            .items
            .iter()
            .filter(|item| matches!(item, MenuItem::Action { name, .. } if name.as_ref() == "About Tempest"))
            .count();
        assert_eq!(about_count, 1, "About Tempest is not duplicated");
        let updates_count = app
            .items
            .iter()
            .filter(|item| matches!(item, MenuItem::Action { name, .. } if name.as_ref() == "Check for Updates…"))
            .count();
        assert_eq!(updates_count, 1, "Check for Updates… is not duplicated");
        assert!(matches!(
            app.items.last(),
            Some(MenuItem::Action { name, action, .. })
                if name.as_ref() == "Quit Tempest" && action.partial_eq(&Quit)
        ));
    }

    #[test]
    fn file_menu_has_new_and_close_window() {
        let bar = menus();
        let file = bar.iter().find(|m| m.name.as_ref() == "File").expect("File menu");
        assert!(file.items.iter().any(|item| matches!(
            item,
            MenuItem::Action { name, action, .. }
                if name.as_ref() == "New Window" && action.partial_eq(&RunCommand("window.new"))
        )));
        assert!(file.items.iter().any(|item| matches!(
            item,
            MenuItem::Action { name, action, .. }
                if name.as_ref() == "Close Window" && action.partial_eq(&RunCommand("window.close"))
        )));
    }

    #[gpui_kit::test]
    fn about_menu_action_opens_about_modal(cx: &mut gpui_kit::TestAppContext) {
        let (_scratch, view, cx) = app_view::test_support::app_on_repo_in_root(cx);
        let core = view.read_with(cx, |app, _| app.core_entity());
        cx.update(|_, cx| register_command_action(core, cx));
        cx.dispatch_action(RunCommand("about"));
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            assert!(app.is_about_open(), "RunCommand(\"about\") opens the About modal");
        });
    }

    #[gpui_kit::test]
    fn check_for_updates_menu_action_runs_update_check(cx: &mut gpui_kit::TestAppContext) {
        let (_scratch, view, cx) = app_view::test_support::app_on_repo_in_root(cx);
        let core = view.read_with(cx, |app, _| app.core_entity());
        cx.update(|_, cx| register_command_action(core, cx));
        cx.dispatch_action(RunCommand("check-for-updates"));
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            assert_eq!(
                app.core_notice(cx).as_deref(),
                Some(tempest_core::update::InstallSource::Development.explanation()),
                "RunCommand(\"check-for-updates\") runs the update check"
            );
        });
    }
}
