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
    architecture_view, change_review_view, console_log_view, fan_out_view, palette,
    scheduled_work_view, session_manager_view, session_panel, worktree_manager_view,
};
pub(crate) use tempest_pr_review::{pr_review_view, pr_triage_view};
pub(crate) use tempest_ui::{
    ai_context_view, assets, diff_comments_ui, history_view, lsp, native, theme,
};
pub(crate) use tempest_vcs_ui::{jj_view, vcs_view};

use std::time::Duration;

use gpui_kit::component::input;
use gpui_kit::{Action, App, AppContext, KeyBinding, Menu, MenuItem, OsAction, actions};
use tempest_core::commands::{COMMANDS, CommandCategory};

actions!(tempest, [Quit]);

/// A menu item that runs one of Tempest's commands, by its id.
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = tempest, no_json)]
struct RunCommand(&'static str);

/// The menu bar: Tempest's available commands grouped by macOS menu bar
/// conventions. Shortcuts are not shown beside custom command items yet: they
/// live in Tempest's own keymap, which the system menu does not read (standard
/// Edit actions like Cut, Copy and Paste use GPUI's keymap and show theirs).
fn menus() -> Vec<Menu> {
    let available = |id: &str| {
        tempest_core::commands::get_command(id)
            .filter(|command| app_view::AVAILABLE_COMMANDS.contains(&command.id))
    };
    let items_for_ids = |ids: &[&str]| -> Vec<MenuItem> {
        ids.iter()
            .filter_map(|id| available(id))
            .map(|command| MenuItem::action(command.label, RunCommand(command.id)))
            .collect()
    };
    let items_for_categories =
        |categories: &[CommandCategory], exclude: &[&str]| -> Vec<MenuItem> {
            COMMANDS
                .iter()
                .filter(|command| categories.contains(&command.category))
                .filter(|command| !exclude.contains(&command.id))
                .filter(|command| app_view::AVAILABLE_COMMANDS.contains(&command.id))
                .map(|command| MenuItem::action(command.label, RunCommand(command.id)))
                .collect()
        };
    let group = |name: &'static str, categories: &[CommandCategory]| Menu {
        name: name.into(),
        items: items_for_categories(categories, &[]),
        disabled: false,
    };

    let mut app_items = items_for_ids(&["about", "check-for-updates"]);
    let app_middle = items_for_categories(
        &[CommandCategory::App],
        &[
            "about",
            "check-for-updates",
            "window.new",
            "window.close",
            "review-stats.export",
            "toggle-sidebar",
        ],
    );
    if !app_items.is_empty() && !app_middle.is_empty() {
        app_items.push(MenuItem::separator());
    }
    app_items.extend(app_middle);
    app_items.extend([MenuItem::separator(), MenuItem::action("Quit Tempest", Quit)]);
    let app = Menu { name: "Tempest".into(), items: app_items, disabled: false };

    // File menu: window lifecycle and file-opening commands. Find in Files is
    // paired with Replace in Files in Edit rather than duplicated here.
    let mut file_items = items_for_ids(&["window.new", "window.close"]);
    let file_open_items = items_for_ids(&[
        "palette.files",
        "palette.recent-files",
        "open-with-neovim",
        "open-with-monaco",
    ]);
    if !file_items.is_empty() && !file_open_items.is_empty() {
        file_items.push(MenuItem::separator());
    }
    file_items.extend(file_open_items);
    let file = Menu { name: "File".into(), items: file_items, disabled: false };

    // Edit menu: standard Cut/Copy/Paste (via OsAction so native views like
    // WKWebView and OS panels handle them natively, and GPUI inputs, editors
    // and terminals receive the actions) plus Find/Replace in Files.
    let mut edit_items = vec![
        MenuItem::os_action("Cut", input::Cut, OsAction::Cut),
        MenuItem::os_action("Copy", input::Copy, OsAction::Copy),
        MenuItem::os_action("Paste", input::Paste, OsAction::Paste),
    ];
    let edit_find_items = items_for_ids(&["find-in-files", "replace-in-files"]);
    if !edit_find_items.is_empty() {
        edit_items.push(MenuItem::separator());
        edit_items.extend(edit_find_items);
    }
    let edit = Menu { name: "Edit".into(), items: edit_items, disabled: false };

    // Tools menu: Command Palette, Review Statistics, and all Editor commands.
    let mut tools_items = items_for_ids(&["palette.toggle", "review-stats.export"]);
    let editor_items = items_for_categories(&[CommandCategory::Editor], &[]);
    if !tools_items.is_empty() && !editor_items.is_empty() {
        tools_items.push(MenuItem::separator());
    }
    tools_items.extend(editor_items);
    let tools = Menu { name: "Tools".into(), items: tools_items, disabled: false };

    let rest = [
        file,
        edit,
        group("Tabs", &[CommandCategory::Tabs]),
        group("Panes", &[CommandCategory::Panes]),
        group("View", &[CommandCategory::View]),
        group(
            "Repository",
            &[CommandCategory::Repo, CommandCategory::Worktree, CommandCategory::Github],
        ),
        tools,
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

/// Forward `log::error!` records (such as GPUI platform/rendering errors) into
/// the in-memory Console Log so production builds surface them too.
struct ConsoleErrorLogger;

static CONSOLE_ERROR_LOGGER: ConsoleErrorLogger = ConsoleErrorLogger;

impl log::Log for ConsoleErrorLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Error
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            tempest_core::console_log::ConsoleLog::global().push(
                tempest_core::console_log::ConsoleStream::Stderr,
                format!("[{}] {}", record.target(), record.args()),
            );
        }
    }

    fn flush(&self) {}
}

fn main() {
    let mut bench_mode = None;
    let mut background = 0;
    let mut raw = std::env::args().skip(1);
    while let Some(arg) = raw.next() {
        match arg.as_str() {
            "--version" | "-V" => {
                println!(
                    "tempest-app {} ({})",
                    env!("CARGO_PKG_VERSION"),
                    tempest_core::config::CHANNEL
                );
                return;
            }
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

    // Capture process stderr/stdout into the in-memory Console Log (while still
    // teeing to the original descriptors when launched from a terminal) so
    // released `.app` bundles can inspect errors in View → Console Log.
    if let Err(error) = tempest_core::console_log::install_stdio_capture() {
        eprintln!("tempest: could not install console log capture: {error}");
    }
    if log::set_logger(&CONSOLE_ERROR_LOGGER).is_ok() {
        log::set_max_level(log::LevelFilter::Error);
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
    tempest_core::console_log::shutdown_stdio_capture();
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

    fn menu_labels(menu: &Menu) -> Vec<&str> {
        menu.items
            .iter()
            .map(|item| match item {
                MenuItem::Separator => "---",
                MenuItem::Action { name, .. } => name.as_ref(),
                MenuItem::Submenu(sub) => sub.name.as_ref(),
                MenuItem::SystemMenu(os) => os.name.as_ref(),
            })
            .collect()
    }

    #[test]
    fn menu_bar_order_and_removed_editor_menu() {
        let bar = menus();
        let names: Vec<&str> = bar.iter().map(|m| m.name.as_ref()).collect();
        assert_eq!(
            names,
            ["Tempest", "File", "Edit", "Tabs", "Panes", "View", "Repository", "Tools", "Help"]
        );
        assert!(!names.contains(&"Editor"), "Editor menu moved into Tools");
    }

    #[test]
    fn tempest_menu_keeps_only_app_items_without_toggle_sidebar() {
        let bar = menus();
        let app = &bar[0];
        assert_eq!(app.name.as_ref(), "Tempest");
        assert_eq!(
            menu_labels(app),
            [
                "About Tempest",
                "Check for Updates…",
                "---",
                "Toggle Silence All Notifications",
                "Toggle PR Auto-Review Globally",
                "Toggle Automatic Ticket Pickup Globally",
                "Install herdr-core…",
                "Settings…",
                "---",
                "Quit Tempest",
            ]
        );
        assert!(!bar.iter().flat_map(|m| &m.items).any(|item| matches!(
            item,
            MenuItem::Action { action, .. } if action.partial_eq(&RunCommand("toggle-sidebar"))
        )));
    }

    #[test]
    fn file_menu_has_window_and_file_commands() {
        let bar = menus();
        let file = bar.iter().find(|m| m.name.as_ref() == "File").expect("File menu");
        assert_eq!(
            menu_labels(file),
            [
                "New Window",
                "Close Window",
                "---",
                "Go to File",
                "Open Recent File",
                "Open with Neovim",
                "Open with Built-in Editor",
            ]
        );
        let expected_ids = [
            "window.new",
            "window.close",
            "palette.files",
            "palette.recent-files",
            "open-with-neovim",
            "open-with-monaco",
        ];
        for id in expected_ids {
            assert!(
                file.items.iter().any(|item| matches!(
                    item,
                    MenuItem::Action { action, .. } if action.partial_eq(&RunCommand(id))
                )),
                "File menu should contain {id}"
            );
        }
    }

    #[test]
    fn edit_menu_has_cut_copy_paste_and_find_replace() {
        let bar = menus();
        let edit = bar.iter().find(|m| m.name.as_ref() == "Edit").expect("Edit menu");
        assert_eq!(
            menu_labels(edit),
            ["Cut", "Copy", "Paste", "---", "Find in Files", "Replace in Files"]
        );
        assert!(matches!(
            &edit.items[0],
            MenuItem::Action { name, action, os_action, .. }
                if name.as_ref() == "Cut"
                    && action.partial_eq(&input::Cut)
                    && *os_action == Some(OsAction::Cut)
        ));
        assert!(matches!(
            &edit.items[1],
            MenuItem::Action { name, action, os_action, .. }
                if name.as_ref() == "Copy"
                    && action.partial_eq(&input::Copy)
                    && *os_action == Some(OsAction::Copy)
        ));
        assert!(matches!(
            &edit.items[2],
            MenuItem::Action { name, action, os_action, .. }
                if name.as_ref() == "Paste"
                    && action.partial_eq(&input::Paste)
                    && *os_action == Some(OsAction::Paste)
        ));
        assert!(matches!(edit.items[3], MenuItem::Separator));
        assert!(matches!(
            &edit.items[4],
            MenuItem::Action { name, action, .. }
                if name.as_ref() == "Find in Files"
                    && action.partial_eq(&RunCommand("find-in-files"))
        ));
        assert!(matches!(
            &edit.items[5],
            MenuItem::Action { name, action, .. }
                if name.as_ref() == "Replace in Files"
                    && action.partial_eq(&RunCommand("replace-in-files"))
        ));
    }

    #[test]
    fn tools_menu_has_palette_review_stats_and_all_editor_commands() {
        let bar = menus();
        let tools = bar.iter().find(|m| m.name.as_ref() == "Tools").expect("Tools menu");
        assert_eq!(
            menu_labels(tools),
            [
                "Show Command Palette",
                "Export Review Statistics",
                "---",
                "Find References",
                "Rename Symbol",
                "Go to Symbol",
                "Signature Help",
                "Format Document",
                "Format Selection",
                "Toggle Git Annotate",
            ]
        );
        for id in [
            "palette.toggle",
            "review-stats.export",
            "editor.find-references",
            "editor.rename",
            "editor.go-to-symbol",
            "editor.signature-help",
            "editor.format-document",
            "editor.format-selection",
            "editor.git-annotate",
        ] {
            assert!(
                tools.items.iter().any(|item| matches!(
                    item,
                    MenuItem::Action { action, .. } if action.partial_eq(&RunCommand(id))
                )),
                "Tools menu should contain {id}"
            );
        }
    }

    #[test]
    fn no_command_is_duplicated_across_the_menu_bar() {
        let bar = menus();
        let mut seen = std::collections::HashSet::new();
        for menu in &bar {
            for item in &menu.items {
                if let MenuItem::Action { name, action, .. } = item
                    && let Some(cmd) = action.as_any().downcast_ref::<RunCommand>()
                {
                    assert!(
                        seen.insert(cmd.0),
                        "command {} ({name}) appeared more than once in the menu bar",
                        cmd.0
                    );
                }
            }
        }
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

    #[test]
    fn view_menu_contains_console_log() {
        let bar = menus();
        let view = bar.iter().find(|m| m.name.as_ref() == "View").expect("View menu");
        assert!(
            view.items.iter().any(|item| matches!(
                item,
                MenuItem::Action { name, action, .. }
                    if name.as_ref() == "Console Log"
                        && action.partial_eq(&RunCommand("console-log"))
            )),
            "View menu should contain Console Log"
        );
    }

    #[gpui_kit::test]
    fn console_log_menu_action_opens_singleton_window_and_closes_cleanly(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let (_scratch, view, cx) = app_view::test_support::app_on_repo_in_root(cx);
        let core = view.read_with(cx, |app, _| app.core_entity());
        cx.update(|_, cx| register_command_action(core.clone(), cx));

        let log = core.read_with(cx, |core, _| core.console_log());
        log.push(tempest_core::console_log::ConsoleStream::Stderr, "tempest: test error");

        let windows_before = cx.update(|_, cx| cx.windows().len());
        cx.dispatch_action(RunCommand("console-log"));
        cx.run_until_parked();

        let first_handle = core.read_with(cx, |core, _| core.console_log_window_handle());
        assert!(first_handle.is_some(), "Console Log window should open");
        assert_eq!(
            cx.update(|_, cx| cx.windows().len()),
            windows_before + 1,
            "Console Log should open as a separate pop-out window"
        );

        // Invoking Console Log again reuses the existing window rather than opening a second one.
        cx.dispatch_action(RunCommand("console-log"));
        cx.run_until_parked();
        assert_eq!(
            core.read_with(cx, |core, _| core.console_log_window_handle()),
            first_handle,
            "second Console Log invocation should reuse the existing window"
        );
        assert_eq!(cx.update(|_, cx| cx.windows().len()), windows_before + 1);

        // With Console Log active, menu commands still run against the
        // workspace window while Console Log stays open, and File → Close
        // Window closes Console Log itself.
        let console_handle = first_handle.unwrap();
        let tab_count_before = view
            .read_with(cx, |app, cx| app.current_pane(cx).map(|pane| pane.tabs.len()).unwrap_or(0));
        cx.update(|_, cx| {
            let _ = console_handle.update(cx, |_, window, _| window.activate_window());
        });
        cx.dispatch_action(RunCommand("help.keymap"));
        cx.run_until_parked();
        let tab_count_after = view
            .read_with(cx, |app, cx| app.current_pane(cx).map(|pane| pane.tabs.len()).unwrap_or(0));
        assert_eq!(
            tab_count_after,
            tab_count_before + 1,
            "menu commands should still run in the workspace window while Console Log is active"
        );
        assert!(
            core.read_with(cx, |core, _| core.console_log_window_handle()).is_some(),
            "Console Log remains open after running a menu command"
        );

        // File → Close Window closes the active Console Log window without closing the main window.
        cx.dispatch_action(RunCommand("window.close"));
        cx.run_until_parked();
        assert!(
            core.read_with(cx, |core, _| core.console_log_window_handle()).is_none(),
            "closing Console Log window clears its tracked handle"
        );
        assert_eq!(
            cx.update(|_, cx| cx.windows().len()),
            windows_before,
            "main Tempest window remains open after closing Console Log"
        );

        // Opening Console Log via AppView::run_command while PR Review is open
        // leaves PR Review open in the main window. Keep `gh` off the network.
        core.update(cx, |core, _| {
            core.set_gh_path_for_test("/usr/bin/false");
        });
        view.update_in(cx, |app, window, cx| {
            app.run_command("pr-dashboard", window, cx);
            app.run_command("console-log", window, cx);
        });
        cx.run_until_parked();
        assert!(
            core.read_with(cx, |core, _| core.console_log_window_handle()).is_some(),
            "AppView::run_command(\"console-log\") opens Console Log"
        );
        assert_eq!(cx.update(|_, cx| cx.windows().len()), windows_before + 1);
    }
}
