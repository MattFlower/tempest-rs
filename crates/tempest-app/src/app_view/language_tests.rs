//! Find References and Rename in the whole app, against the stand-in
//! language server: the keys reach the editor in front, a reference in
//! another file brings its tab forward at the line, and a rename changes the editors of the
//! tabs behind. Skipped when `python3` is not installed.

use gpui_kit::{Entity, TestAppContext, VisualTestContext};

use super::AppView;
use super::test_support::{app_on_repo, eventually};
use crate::editor_view::EditorView;

/// The editor of the tab in front.
fn front(view: &Entity<AppView>, cx: &mut VisualTestContext) -> Option<Entity<EditorView>> {
    view.read_with(cx, |app, cx| {
        let tab = app.current_pane(cx)?.selected_tab()?;
        app.core.read(cx).editors.get(&tab.id).cloned()
    })
}

/// Open a file and wait for its editor and its language server.
fn open(view: &Entity<AppView>, path: &str, cx: &mut VisualTestContext) -> Entity<EditorView> {
    view.update_in(cx, |app, window, cx| app.open_file(path, None, None, window, cx));
    eventually(cx, "the file's language server is ready", |cx| {
        front(view, cx)
            .is_some_and(|editor| editor.read_with(cx, |editor, _| editor.server_ready()))
    });
    front(view, cx).unwrap()
}

#[gpui_kit::test]
fn references_and_rename_work_across_tabs(cx: &mut TestAppContext) {
    let (scratch, view, cx) = app_on_repo(cx);
    let Some(registry) = crate::lsp::testing::fake_registry(&scratch.config) else {
        eprintln!("skipped: python3 is not installed");
        return;
    };
    view.update(cx, |app, cx| {
        app.core.update(cx, |core, _| core.lsp = Some(registry.clone()));
    });
    let (first, second) =
        (format!("{}/first.txt", scratch.worktree), format!("{}/second.txt", scratch.worktree));
    std::fs::write(&first, "alpha - beta\n").unwrap();
    std::fs::write(&second, "more\nsee beta\n").unwrap();

    let behind = open(&view, &second, cx);
    let editor = open(&view, &first, cx);
    editor.update(cx, |editor, cx| editor.set_cursor(9, cx));

    // Shift+F12, through the app's own handling of keys, lists both uses.
    cx.simulate_keystrokes("shift-f12");
    eventually(cx, "the references are listed", |cx| {
        !editor.read_with(cx, |editor, cx| editor.picker_labels(cx)).is_empty()
    });
    assert_eq!(
        editor.read_with(cx, |editor, cx| editor.picker_labels(cx)),
        ["first.txt:1", "second.txt:2"]
    );
    // The one in the other file brings its tab forward, at its line.
    cx.simulate_keystrokes("down enter");
    eventually(cx, "the other file is in front", |cx| front(&view, cx).as_ref() == Some(&behind));
    assert_eq!(behind.read_with(cx, |editor, cx| editor.cursor_line(cx)), Some(1));

    // F2 in the first file renames in both; neither is saved.
    let editor = open(&view, &first, cx);
    editor.update(cx, |editor, cx| editor.set_cursor(9, cx));
    cx.simulate_keystrokes("f2");
    eventually(cx, "the new name is asked for", |cx| {
        editor.read_with(cx, |editor, _| editor.asking_new_name())
    });
    cx.simulate_input("gamma");
    cx.simulate_keystrokes("enter");
    eventually(cx, "it is renamed", |cx| {
        editor.read_with(cx, |editor, _| editor.messages()) != (None, None)
    });
    assert_eq!(
        editor.read_with(cx, |editor, _| editor.messages()),
        (Some("Renamed beta to gamma: 2 places in 2 files.".to_owned()), None)
    );
    assert_eq!(editor.read_with(cx, |editor, cx| editor.text(cx)), "alpha - gamma\n");
    assert_eq!(behind.read_with(cx, |editor, cx| editor.text(cx)), "more\nsee gamma\n");
    assert!(editor.read_with(cx, |editor, _| editor.is_dirty()));
    assert!(behind.read_with(cx, |editor, _| editor.is_dirty()));
    assert_eq!(std::fs::read_to_string(&second).unwrap(), "more\nsee beta\n");
    registry.stop_all_and_wait();
}

#[gpui_kit::test]
fn editor_language_and_formatting_keys_use_keymap_and_rebind(cx: &mut TestAppContext) {
    use tempest_core::commands::{COMMANDS, CommandCategory, Keymap};

    let (scratch, view, cx) = app_on_repo(cx);
    let Some(registry) = crate::lsp::testing::fake_registry(&scratch.config) else {
        eprintln!("skipped: python3 is not installed");
        return;
    };
    view.update(cx, |app, cx| {
        app.core.update(cx, |core, _| core.lsp = Some(registry.clone()));
    });

    // All editor commands are registered under Editor and available.
    for id in [
        "editor.find-references",
        "editor.rename",
        "editor.go-to-symbol",
        "editor.signature-help",
        "editor.format-document",
        "editor.format-selection",
        "editor.git-annotate",
    ] {
        let cmd = COMMANDS.iter().find(|c| c.id == id).expect(id);
        assert_eq!(cmd.category, CommandCategory::Editor);
        assert!(super::AVAILABLE_COMMANDS.contains(&id), "{id} not available");
    }

    let file = format!("{}/sample.txt", scratch.worktree);
    std::fs::write(&file, "def alpha\ncall(1, 2)\nsecond line\n").unwrap();
    let editor = open(&view, &file, cx);

    // ⌘⇧O opens Go to Symbol through AppView's keymap.
    cx.simulate_keystrokes("cmd-shift-o");
    eventually(cx, "symbols are listed", |cx| {
        editor.read_with(cx, |editor, cx| editor.picker_labels(cx)) == ["alpha"]
    });
    cx.simulate_keystrokes("escape");

    // ⌃⇧Space asks for signature help inside `call(1, 2)`.
    editor.update(cx, |editor, cx| editor.set_cursor(18, cx));
    cx.simulate_keystrokes("ctrl-shift-space");
    eventually(cx, "signature help is shown", |cx| {
        editor.read_with(cx, |editor, _| editor.shown_signature().is_some())
    });
    cx.simulate_keystrokes("escape");

    // ⌘⌥⇧F formats only the selected range ("second").
    editor.update(cx, |editor, cx| editor.set_selected_range_for_test(21..27, cx));
    cx.simulate_keystrokes("cmd-alt-shift-f");
    eventually(cx, "selection is formatted", |cx| {
        editor.read_with(cx, |editor, cx| editor.text(cx)) == "def alpha\ncall(1, 2)\nSECOND line\n"
    });

    // ⌥⇧F formats the document (uppercases the first line).
    cx.simulate_keystrokes("alt-shift-f");
    eventually(cx, "document is formatted", |cx| {
        editor.read_with(cx, |editor, cx| editor.text(cx)) == "DEF ALPHA\ncall(1, 2)\nSECOND line\n"
    });

    // Rebinding Rename to cmd+alt+r and unbinding Find References takes effect.
    view.update(cx, |app, cx| {
        app.core.update(cx, |core, _| {
            let mut overrides = std::collections::BTreeMap::new();
            overrides.insert("editor.rename".to_owned(), Some("cmd+alt+r".to_owned()));
            overrides.insert("editor.find-references".to_owned(), None);
            core.keybinding_overrides = Some(overrides);
            core.keymap =
                Keymap::new_available(core.keybinding_overrides.as_ref(), super::is_available);
        });
    });
    editor.update(cx, |editor, cx| editor.set_cursor(5, cx));
    // Old F2 no longer opens rename.
    cx.simulate_keystrokes("f2");
    cx.run_until_parked();
    assert!(!editor.read_with(cx, |editor, _| editor.asking_new_name()));
    // Unbound ⇧F12 no longer opens references.
    cx.simulate_keystrokes("shift-f12");
    cx.run_until_parked();
    assert!(editor.read_with(cx, |editor, cx| editor.picker_labels(cx)).is_empty());
    // Rebound cmd+alt+r opens rename.
    cx.simulate_keystrokes("cmd-alt-r");
    eventually(cx, "rebound shortcut opens rename", |cx| {
        editor.read_with(cx, |editor, _| editor.asking_new_name())
    });
    cx.simulate_keystrokes("escape");

    // Keymap help opens cleanly with the Editor section.
    view.update_in(cx, |app, window, cx| app.run_command("help.keymap", window, cx));
    cx.run_until_parked();

    registry.stop_all_and_wait();
}

#[gpui_kit::test]
fn editor_shortcuts_yield_to_find_bar_and_modals(cx: &mut TestAppContext) {
    let (scratch, view, cx) = app_on_repo(cx);
    let Some(registry) = crate::lsp::testing::fake_registry(&scratch.config) else {
        eprintln!("skipped: python3 is not installed");
        return;
    };
    view.update(cx, |app, cx| {
        app.core.update(cx, |core, _| core.lsp = Some(registry.clone()));
    });

    let file = format!("{}/sample.txt", scratch.worktree);
    std::fs::write(&file, "def alpha\n").unwrap();
    let editor = open(&view, &file, cx);
    editor.update(cx, |editor, cx| editor.set_cursor(5, cx));

    // Opening the editor's Find bar moves focus out of the document text, so
    // editor-scoped shortcuts like F2 must not fire Rename.
    cx.simulate_keystrokes("secondary-f");
    cx.run_until_parked();
    cx.simulate_keystrokes("f2");
    cx.run_until_parked();
    std::thread::sleep(std::time::Duration::from_millis(80));
    cx.run_until_parked();
    assert!(!editor.read_with(cx, |editor, _| editor.asking_new_name()));

    // Closing Find and opening a modal (Settings) blocks menu/command dispatch
    // to the editor behind it.
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    view.update_in(cx, |app, window, cx| {
        app.run_command("open-settings", window, cx);
        app.run_command("editor.rename", window, cx);
    });
    cx.run_until_parked();
    std::thread::sleep(std::time::Duration::from_millis(80));
    cx.run_until_parked();
    assert!(!editor.read_with(cx, |editor, _| editor.asking_new_name()));

    registry.stop_all_and_wait();
}

#[gpui_kit::test]
fn git_annotate_shortcut_toggles_blame_in_native_editor(cx: &mut TestAppContext) {
    let (scratch, view, cx) = app_on_repo(cx);
    let file = format!("{}/notes.txt", scratch.worktree);
    view.update_in(cx, |app, window, cx| app.open_file(&file, None, None, window, cx));
    eventually(cx, "editor ready", |cx| {
        front(&view, cx).is_some_and(|e| e.read_with(cx, |e, cx| e.ready_text(cx).is_some()))
    });
    let editor = front(&view, cx).unwrap();
    assert!(!editor.read_with(cx, |e, _| e.is_blame_open()));

    // ⌘⌥G toggles Git Annotate on the focused editor via AppView's keymap.
    cx.simulate_keystrokes("cmd-alt-g");
    eventually(cx, "git annotate loads blame for committed file", |cx| {
        editor.read_with(cx, |e, _| e.is_blame_open() && e.blame_file().is_some())
    });

    // Pressing ⌘⌥G again toggles Git Annotate off.
    cx.simulate_keystrokes("cmd-alt-g");
    eventually(cx, "git annotate closes", |cx| editor.read_with(cx, |e, _| !e.is_blame_open()));
}
