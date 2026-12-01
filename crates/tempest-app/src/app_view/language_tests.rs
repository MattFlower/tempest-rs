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
    view.read_with(cx, |app, _| {
        let tab = app.current_pane()?.selected_tab()?;
        app.editors.get(&tab.id).cloned()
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
    view.update(cx, |app, _| app.lsp = Some(registry.clone()));
    let (first, second) =
        (format!("{}/first.txt", scratch.workspace), format!("{}/second.txt", scratch.workspace));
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
