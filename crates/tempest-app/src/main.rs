//! Tempest.
//!
//! ```text
//! tempest-app                      the application
//! tempest-app --bench-echo         terminal benchmarks; see bench.rs
//! tempest-app --bench-cat FILE
//! tempest-app --background N
//! ```

mod ai_context_view;
mod app_view;
mod assets;
mod bench;
mod browser_server;
mod browser_view;
mod code_review_guide;
mod code_review_panels;
mod code_review_view;
mod diff_comments_ui;
mod editor_view;
mod fan_out_view;
mod history_view;
mod host_fs;
mod jj_view;
mod lsp;
mod mermaid_render;
mod native;
mod palette;
mod scheduled_work_view;
mod session_manager_view;
mod session_panel;
mod terminal_view;
mod theme;
mod vcs_view;
mod workspace_edit;
mod worktree_manager_view;

use std::time::Duration;

use gpui_kit::{
    Action, App, AppContext, Bounds, KeyBinding, Menu, MenuItem, WindowBounds, WindowOptions,
    actions, px, size,
};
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
            .filter(|command| command.id != "about")
            .filter(|command| app_view::AVAILABLE_COMMANDS.contains(&command.id))
            .map(|command| MenuItem::action(command.label, RunCommand(command.id)))
            .collect(),
        disabled: false,
    };
    let mut app = group("Tempest", &[CommandCategory::App, CommandCategory::Palette]);
    if let Some(about) = tempest_core::commands::get_command("about")
        .filter(|command| app_view::AVAILABLE_COMMANDS.contains(&command.id))
    {
        app.items.splice(
            0..0,
            [MenuItem::action(about.label, RunCommand(about.id)), MenuItem::separator()],
        );
    }
    app.items.extend([MenuItem::separator(), MenuItem::action("Quit Tempest", Quit)]);
    let rest = [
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

/// Wire the system menu's `RunCommand` action into the application window.
fn register_command_action(
    window: gpui_kit::AnyWindowHandle,
    view: gpui_kit::Entity<app_view::AppView>,
    cx: &mut App,
) {
    cx.on_action(move |command: &RunCommand, cx| {
        let (id, view) = (command.0, view.clone());
        cx.defer(move |cx| {
            let ran = window.update(cx, |_, window, cx| {
                view.update(cx, |view, cx| view.run_command(id, window, cx));
            });
            if let Err(error) = ran {
                eprintln!("could not run {id} from the menu: {error}");
            }
        });
    });
}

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

    gpui_kit::application().with_assets(assets::AppAssets).run(|cx: &mut App| {
        gpui_kit::init(cx);
        // The theme the settings ask for, known before the first frame so
        // that the window does not come up in the other one. (A small file,
        // read once at startup.) Without this the component library
        // follows the system.
        let config =
            tempest_core::config::AppConfig::load(&tempest_core::config::Paths::from_env());
        theme::set_light(config.theme == Some(tempest_core::config::Theme::Light), cx);
        // Everything but quitting goes through Tempest's own keymap; see AppView::on_key.
        cx.bind_keys([KeyBinding::new("cmd-q", Quit, None)]);
        // And a browser pane's own keys, which apply only inside one.
        cx.bind_keys(browser_view::key_bindings());
        // And a terminal's: Tab is the program's, not a move to the next control.
        cx.bind_keys(terminal_view::key_bindings());
        // And the About modal's: Tab stays inside the dialog.
        cx.bind_keys(app_view::about_key_bindings());
        cx.set_menus(menus());

        let bounds = Bounds::centered(None, size(px(1400.), px(900.)), cx);
        // The title bar is the app's own: it holds the worktree's toolbar.
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            ..gpui_kit::component::TitleBar::window_options()
        };
        let (window, view) = gpui_kit::open_window(options, cx, |window, cx| {
            window.set_window_title("Tempest");
            cx.new(|cx| app_view::AppView::new(window, cx))
        })
        .expect("open window");

        // A menu item's action reaches these while the window is being
        // updated, when the window cannot be updated again: the work waits
        // for that update to end.
        // The view decides whether a quit needs confirming.
        let quit_view = view.clone();
        cx.on_action(move |_: &Quit, cx| {
            let quit_view = quit_view.clone();
            cx.defer(move |cx| {
                let asked = window.update(cx, |_, window, cx| {
                    quit_view.update(cx, |view, cx| view.request_quit(window, cx));
                });
                if asked.is_err() {
                    cx.quit();
                }
            });
        });
        // A click on one of Tempest's banners (only those posted through the
        // notification centre, from a bundle) brings Tempest and the tab it
        // is about forward. GPUI calls this between updates, not inside one,
        // so it can update the window at once; deferred, the work would wait
        // for some later, unrelated update.
        let clicked_view = view.clone();
        let smoke_view = view.clone();
        cx.on_system_notification_response(move |response, cx| {
            let terminal_id =
                tempest_core::attention::notification_terminal(&response.tag).map(str::to_owned);
            cx.activate(true);
            let _ = window.update(cx, |_, window, cx| {
                window.activate_window();
                if let Some(terminal_id) = terminal_id {
                    clicked_view.update(cx, |view, cx| view.focus_terminal(terminal_id, cx));
                }
            });
        });
        // Asked once per install, before any banner: one posted while the
        // question is open is never shown.
        native::request_notification_permission();
        // Reopened: the banner that said sessions were left running when
        // Tempest last quit has done its job.
        native::withdraw_notification(native::SESSIONS_KEPT_NOTIFICATION, cx);
        register_command_action(window, view, cx);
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
        if let Some(delay) = std::env::var("TEMPEST_SMOKE_CLOSE").ok().and_then(|s| smoke_delay(&s))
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
    fn about_tempest_is_first_in_the_application_menu() {
        let bar = menus();
        let app = &bar[0];
        assert_eq!(app.name.as_ref(), "Tempest");
        assert!(matches!(
            &app.items[0],
            MenuItem::Action { name, action, .. }
                if name.as_ref() == "About Tempest" && action.partial_eq(&RunCommand("about"))
        ));
        assert!(matches!(app.items[1], MenuItem::Separator));
        let about_count = app
            .items
            .iter()
            .filter(|item| matches!(item, MenuItem::Action { name, .. } if name.as_ref() == "About Tempest"))
            .count();
        assert_eq!(about_count, 1, "About Tempest is not duplicated");
        assert!(matches!(
            app.items.last(),
            Some(MenuItem::Action { name, action, .. })
                if name.as_ref() == "Quit Tempest" && action.partial_eq(&Quit)
        ));
    }

    #[gpui_kit::test]
    fn about_menu_action_opens_about_modal(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::VisualContext;

        let (_scratch, view, cx) = app_view::test_support::app_on_repo_in_root(cx);
        let window = cx.window_handle();
        cx.update(|_, cx| register_command_action(window, view.clone(), cx));
        cx.dispatch_action(RunCommand("about"));
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            assert!(app.is_about_open(), "RunCommand(\"about\") opens the About modal");
        });
    }
}
