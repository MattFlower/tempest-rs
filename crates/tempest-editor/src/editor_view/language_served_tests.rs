//! The editor against the stand-in language server of `tempest-lsp`'s
//! tests: references, symbols, signature help and rename, by their keys.
//! Skipped when `python3` is not installed.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::{AppContext as _, Entity, TestAppContext, VisualTestContext};
use tempest_lsp::registry::Registry;

use super::super::{Content, EditorView, EditorViewEvent};
use tempest_ui::lsp::LspContext;

// The text input's own keys, which follow the platform: Command on macOS,
// Control (and Control-Y to redo) elsewhere.
const UNDO: &str = if cfg!(target_os = "macos") { "cmd-z" } else { "ctrl-z" };
const REDO: &str = if cfg!(target_os = "macos") { "cmd-shift-z" } else { "ctrl-y" };
const PASTE: &str = if cfg!(target_os = "macos") { "cmd-v" } else { "ctrl-v" };

/// A scratch folder and a registry whose server is the stand-in.
struct Served {
    _dir: tempfile::TempDir,
    root: PathBuf,
    registry: Registry,
}

impl Drop for Served {
    fn drop(&mut self) {
        self.registry.stop_all_and_wait();
    }
}

fn served() -> Option<Served> {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let registry = tempest_ui::lsp::testing::fake_registry(&root)?;
    let files = root.join("files");
    std::fs::create_dir_all(&files).unwrap();
    Some(Served { _dir: dir, root: files, registry })
}

fn eventually(
    cx: &mut VisualTestContext,
    what: &str,
    mut done: impl FnMut(&mut VisualTestContext) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        assert!(Instant::now() < deadline, "never happened: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

impl Served {
    fn file(&self, name: &str, contents: &str) -> PathBuf {
        let path = self.root.join(name);
        std::fs::write(&path, contents).unwrap();
        path
    }

    fn on_disk(&self, name: &str) -> String {
        std::fs::read_to_string(self.root.join(name)).unwrap()
    }

    fn lsp(&self) -> Option<LspContext> {
        Some(LspContext {
            registry: self.registry.clone(),
            workspace_path: self.root.to_string_lossy().into_owned(),
        })
    }

    /// The window's editor, on a file with a server, loaded and ready.
    fn window<'a>(
        &self,
        cx: &'a mut TestAppContext,
        name: &str,
        contents: &str,
    ) -> (Entity<EditorView>, &'a mut VisualTestContext) {
        self.window_with_settings(cx, name, contents, None)
    }

    /// As [`Self::window`], with explicit formatting settings.
    fn window_with_settings<'a>(
        &self,
        cx: &'a mut TestAppContext,
        name: &str,
        contents: &str,
        settings: Option<super::super::FormatSettings>,
    ) -> (Entity<EditorView>, &'a mut VisualTestContext) {
        cx.executor().allow_parking();
        cx.update(gpui_kit::init);
        let (path, lsp) = (self.file(name, contents), self.lsp());
        let (view, cx) = cx.add_window_view(|window, cx| {
            EditorView::new(path, None, None, lsp, settings, window, cx)
        });
        ready(&view, true, cx);
        view.update_in(cx, |view, window, cx| view.focus(window, cx));
        cx.run_until_parked();
        (view, cx)
    }

    /// Another editor in the same window, not drawn: a tab behind.
    fn behind(
        &self,
        cx: &mut VisualTestContext,
        path: &Path,
        with_server: bool,
    ) -> Entity<EditorView> {
        let lsp = self.lsp().filter(|_| with_server);
        let path = path.to_path_buf();
        let view = cx.update(|window, cx| {
            cx.new(|cx| EditorView::new(path, None, None, lsp, None, window, cx))
        });
        ready(&view, with_server, cx);
        view
    }
}

/// Wait for the file to be loaded and, if it has one, its server to be ready.
fn ready(view: &Entity<EditorView>, with_server: bool, cx: &mut VisualTestContext) {
    eventually(cx, "the file is loaded", |cx| {
        view.read_with(cx, |view, _| matches!(view.content, Content::Ready(_)))
    });
    if with_server {
        eventually(cx, "the server is ready", |cx| {
            view.read_with(cx, |view, _| {
                view.sync.as_ref().is_some_and(|sync| sync.capabilities().is_some())
            })
        });
    }
}

fn text_of(view: &Entity<EditorView>, cx: &mut VisualTestContext) -> String {
    view.read_with(cx, |view, cx| match &view.content {
        Content::Ready(state) => state.read(cx).value().to_string(),
        _ => String::new(),
    })
}

/// Put the cursor at a byte of the text.
fn cursor_to(view: &Entity<EditorView>, at: usize, cx: &mut VisualTestContext) {
    view.update(cx, |view, cx| {
        if let Content::Ready(state) = &view.content {
            state.update(cx, |state, cx| state.set_selected_range(at..at, cx));
        }
    });
}

fn cursor_line(view: &Entity<EditorView>, cx: &mut VisualTestContext) -> u32 {
    view.read_with(cx, |view, cx| match &view.content {
        Content::Ready(state) => state.read(cx).cursor_position().line,
        _ => u32::MAX,
    })
}

fn labels(view: &Entity<EditorView>, cx: &mut VisualTestContext) -> Vec<String> {
    view.read_with(cx, |view, cx| view.picker_labels(cx))
}

fn run(view: &Entity<EditorView>, command_id: &str, cx: &mut VisualTestContext) {
    assert!(view.update_in(cx, |view, window, cx| view.run_command(command_id, window, cx)));
}

#[gpui_kit::test]
fn references_are_listed_and_lead_to_their_places(cx: &mut TestAppContext) {
    let Some(served) = served() else {
        eprintln!("skipped: python3 is not installed");
        return;
    };
    let (view, cx) = served.window(cx, "a.txt", "alpha - beta\nbeta gamma\n");
    let other = served.file("b.txt", "see beta\n");
    let _behind = served.behind(cx, &other, true);
    let opened = Rc::new(RefCell::new(Vec::new()));
    let seen = opened.clone();
    cx.update(|_, cx| {
        cx.subscribe(&view, move |_, event: &EditorViewEvent, _| {
            if let EditorViewEvent::OpenFile { path, line } = event {
                seen.borrow_mut().push((path.clone(), *line));
            }
        })
        .detach()
    });

    // On a space between names there is nothing to find, and it says so.
    cursor_to(&view, 6, cx);
    run(&view, "editor.find-references", cx);
    eventually(cx, "it says there are none", |cx| {
        view.read_with(cx, |view, _| view.said.as_deref() == Some("No references found."))
    });

    // On `beta`: every use, this file's first, each with its line.
    cursor_to(&view, 9, cx);
    run(&view, "editor.find-references", cx);
    eventually(cx, "the references are listed", |cx| !labels(&view, cx).is_empty());
    assert_eq!(labels(&view, cx), ["a.txt:1", "a.txt:2", "b.txt:1"]);
    let details: Vec<String> = view.read_with(cx, |view, _| {
        view.picker.as_ref().unwrap().rows.iter().map(|row| row.detail.clone()).collect()
    });
    assert_eq!(details, ["alpha - beta", "beta gamma", "see beta"]);

    // The second is in this file: the cursor goes to its line.
    cx.simulate_keystrokes("down enter");
    assert!(view.read_with(cx, |view, _| view.picker.is_none()));
    assert_eq!(cursor_line(&view, cx), 1);
    assert!(opened.borrow().is_empty());

    // Typing narrows the list; the one in the other file opens that file.
    run(&view, "editor.find-references", cx);
    eventually(cx, "the references are listed again", |cx| !labels(&view, cx).is_empty());
    cx.simulate_input("b.t");
    assert_eq!(labels(&view, cx), ["b.txt:1"]);
    cx.simulate_keystrokes("enter");
    assert_eq!(*opened.borrow(), [(other.to_string_lossy().into_owned(), Some(1))]);

    // Escape puts the list away and changes nothing.
    run(&view, "editor.find-references", cx);
    eventually(cx, "the references are listed a third time", |cx| !labels(&view, cx).is_empty());
    cx.simulate_keystrokes("escape");
    assert!(view.read_with(cx, |view, _| view.picker.is_none()));
    assert_eq!(opened.borrow().len(), 1);
}

#[gpui_kit::test]
fn the_symbols_of_a_file_are_listed_to_jump_to(cx: &mut TestAppContext) {
    let Some(served) = served() else {
        eprintln!("skipped: python3 is not installed");
        return;
    };
    let (view, cx) = served.window(cx, "a.txt", "def one\n  def inner\ntext\ndef two\n");
    run(&view, "editor.go-to-symbol", cx);
    eventually(cx, "the symbols are listed", |cx| !labels(&view, cx).is_empty());
    assert_eq!(labels(&view, cx), ["one", "inner", "two"]);
    let inner = view.read_with(cx, |view, _| view.picker.as_ref().unwrap().rows[1].clone());
    assert_eq!((inner.depth, inner.detail.as_str()), (1, "method"));
    cx.simulate_input("tw");
    assert_eq!(labels(&view, cx), ["two"]);
    cx.simulate_keystrokes("enter");
    assert_eq!(cursor_line(&view, cx), 3);
    // And the keyboard is back in the text.
    cx.simulate_input("!");
    assert!(text_of(&view, cx).contains("def !two"));
}

#[gpui_kit::test]
fn the_signature_follows_the_arguments_as_they_are_typed(cx: &mut TestAppContext) {
    let Some(served) = served() else {
        eprintln!("skipped: python3 is not installed");
        return;
    };
    let (view, cx) = served.window(cx, "a.txt", "\n");
    let shown = |view: &Entity<EditorView>, cx: &mut VisualTestContext| {
        view.read_with(cx, |view, _| view.shown_signature())
    };
    cx.simulate_input("plain");
    cx.run_until_parked();
    assert_eq!(shown(&view, cx), None, "nothing is asked until a call is opened");

    let on = |parameter: &str| Some(("call(first, second)".to_owned(), Some(parameter.to_owned())));
    cx.simulate_input("(");
    eventually(cx, "the first argument is marked", |cx| shown(&view, cx) == on("first"));
    cx.simulate_input("1");
    eventually(cx, "it stays while the argument is typed", |cx| shown(&view, cx) == on("first"));
    cx.simulate_input(",");
    eventually(cx, "the second argument is marked", |cx| shown(&view, cx) == on("second"));
    // Escape puts it away, and it stays away until the next argument.
    cx.simulate_keystrokes("escape");
    assert_eq!(shown(&view, cx), None);
    cx.simulate_input("2");
    cx.run_until_parked();
    assert_eq!(shown(&view, cx), None);
    // Asked for by hand, it is back; and gone once the call is closed.
    run(&view, "editor.signature-help", cx);
    eventually(cx, "it is shown when asked for", |cx| shown(&view, cx) == on("second"));
    cursor_to(&view, 0, cx);
    cx.simulate_keystrokes("right");
    eventually(cx, "it goes when the cursor leaves the call", |cx| shown(&view, cx).is_none());
}

#[gpui_kit::test]
fn a_rename_reaches_open_editors_and_files_on_disk(cx: &mut TestAppContext) {
    let Some(served) = served() else {
        eprintln!("skipped: python3 is not installed");
        return;
    };
    let (view, cx) = served.window(cx, "a.txt", "old - one\nuse old\n");
    let open = served.file("b.txt", "old two\n");
    let closed = served.file("c.txt", "old three\n");
    served.file("d.md", "old, but not this server's\n");
    let behind = served.behind(cx, &open, true);
    let said = |view: &Entity<EditorView>, cx: &mut VisualTestContext| {
        view.read_with(cx, |view, _| (view.said.clone(), view.notice.clone()))
    };
    let asking = |view: &Entity<EditorView>, cx: &mut VisualTestContext| {
        view.read_with(cx, |view, _| view.rename.as_ref().map(|rename| rename.old.clone()))
    };

    // Where there is no name the server refuses, and nothing is asked.
    cursor_to(&view, 4, cx);
    run(&view, "editor.rename", cx);
    eventually(cx, "it says it cannot", |cx| {
        said(&view, cx).0.as_deref() == Some("This cannot be renamed.")
    });
    assert_eq!(asking(&view, cx), None);

    // On the name: asked with the name as it is; Escape leaves all as it was.
    cursor_to(&view, 1, cx);
    run(&view, "editor.rename", cx);
    eventually(cx, "the new name is asked for", |cx| asking(&view, cx).is_some());
    assert_eq!(asking(&view, cx).as_deref(), Some("old"));
    cx.simulate_keystrokes("escape");
    assert_eq!(asking(&view, cx), None);
    assert_eq!(text_of(&view, cx), "old - one\nuse old\n");

    // A rename the server would do by moving a file is refused whole.
    run(&view, "editor.rename", cx);
    eventually(cx, "the new name is asked for again", |cx| asking(&view, cx).is_some());
    cx.simulate_input("moved");
    cx.simulate_keystrokes("enter");
    eventually(cx, "it says why not", |cx| said(&view, cx).1.is_some());
    assert_eq!(
        said(&view, cx).1.as_deref(),
        Some("Not renamed: it would create, rename or delete files.")
    );
    assert_eq!(text_of(&view, cx), "old - one\nuse old\n");

    // The real thing: this editor, the one behind, and the file no one has open.
    run(&view, "editor.rename", cx);
    eventually(cx, "the new name is asked for a third time", |cx| asking(&view, cx).is_some());
    cx.simulate_input("fresh");
    cx.simulate_keystrokes("enter");
    eventually(cx, "it is renamed", |cx| said(&view, cx).0.is_some());
    assert_eq!(
        said(&view, cx),
        (
            Some("Renamed old to fresh: 4 places in 3 files, 1 of them changed on disk.".into()),
            None
        )
    );
    assert_eq!(text_of(&view, cx), "fresh - one\nuse fresh\n");
    assert_eq!(text_of(&behind, cx), "fresh two\n");
    assert_eq!(served.on_disk("c.txt"), "fresh three\n");
    // The server is told of the file changed on disk, and of no other.
    let watched = served
        .registry
        .request(
            &served.root.to_string_lossy(),
            "plaintext",
            "test/watched",
            serde_json::Value::Null,
            Duration::from_secs(5),
        )
        .unwrap()
        .unwrap();
    let uri = tempest_lsp::file_uri(&closed.to_string_lossy());
    assert_eq!(watched, serde_json::json!([{ "uri": uri, "type": 2 }]));
    // Open files are changed in their editors and left unsaved; a file of
    // another kind is not the server's to change.
    assert!(view.read_with(cx, |view, _| view.is_dirty()));
    assert!(behind.read_with(cx, |view, _| view.is_dirty()));
    assert_eq!(served.on_disk("a.txt"), "old - one\nuse old\n");
    assert_eq!(served.on_disk("b.txt"), "old two\n");
    assert_eq!(served.on_disk("d.md"), "old, but not this server's\n");

    // In this editor it is one step, which can be undone.
    cx.simulate_keystrokes(UNDO);
    assert_eq!(text_of(&view, cx), "old - one\nuse old\n");
    cx.simulate_keystrokes(REDO);
    assert_eq!(text_of(&view, cx), "fresh - one\nuse fresh\n");

    // A file open with unsaved changes its server has not seen (it has
    // none): the server would be renaming what is on disk. Nothing is done.
    let unseen = served.behind(cx, &closed, false);
    unseen.update_in(cx, |view, window, cx| {
        view.apply_server_text("fresh three, typed over\n", window, cx)
    });
    cx.run_until_parked();
    assert!(unseen.read_with(cx, |view, _| view.is_dirty()));
    cursor_to(&view, 1, cx);
    run(&view, "editor.rename", cx);
    eventually(cx, "the new name is asked for a fourth time", |cx| asking(&view, cx).is_some());
    cx.simulate_input("last");
    cx.simulate_keystrokes("enter");
    eventually(cx, "it says why not again", |cx| said(&view, cx).1.is_some());
    assert_eq!(
        said(&view, cx).1.as_deref(),
        Some("Not renamed: c.txt has unsaved changes the language server has not seen.")
    );
    assert_eq!(text_of(&view, cx), "fresh - one\nuse fresh\n");
    assert_eq!(text_of(&behind, cx), "fresh two\n");
    assert_eq!(served.on_disk("c.txt"), "fresh three\n");
}

/// Rename the name at a byte of the text, and return what is
/// said of it: that it was done, or why it was not.
fn rename_by_keys(
    view: &Entity<EditorView>,
    at: usize,
    new: &str,
    cx: &mut VisualTestContext,
) -> (Option<String>, Option<String>) {
    view.update(cx, |view, _| (view.said, view.notice) = (None, None));
    cursor_to(view, at, cx);
    run(view, "editor.rename", cx);
    eventually(cx, "the new name is asked for", |cx| {
        view.read_with(cx, |view, _| view.rename.is_some())
    });
    cx.simulate_input(new);
    cx.simulate_keystrokes("enter");
    eventually(cx, "the rename is done or refused", |cx| {
        view.read_with(cx, |view, _| view.said.is_some() || view.notice.is_some())
    });
    view.read_with(cx, |view, _| (view.said.clone(), view.notice.clone()))
}

#[gpui_kit::test]
fn a_rename_goes_by_the_servers_versions_and_stays_in_the_workspace(cx: &mut TestAppContext) {
    let Some(served) = served() else {
        eprintln!("skipped: python3 is not installed");
        return;
    };
    let (view, cx) = served.window(cx, "a.txt", "old - one\n");
    let open = served.file("b.txt", "old two\n");
    served.file("c.txt", "old three\n");
    let behind = served.behind(cx, &open, true);

    // The server says which version of each open document its edits are
    // of. One that is not the version it was last told: nothing is done.
    let (said, notice) = rename_by_keys(&view, 1, "outdated", cx);
    assert_eq!(
        (said, notice.as_deref()),
        (None, Some("Not renamed: a.txt is not at the version the language server answered for."))
    );
    assert_eq!(text_of(&view, cx), "old - one\n");
    assert_eq!(text_of(&behind, cx), "old two\n");
    assert_eq!(served.on_disk("c.txt"), "old three\n");

    // The versions it was told (and none for the file that is not open).
    let (said, notice) = rename_by_keys(&view, 1, "versioned", cx);
    assert_eq!(
        (said.as_deref(), notice),
        (Some("Renamed old to versioned: 3 places in 3 files, 1 of them changed on disk."), None)
    );
    assert_eq!(text_of(&view, cx), "versioned - one\n");
    assert_eq!(text_of(&behind, cx), "versioned two\n");
    assert_eq!(served.on_disk("c.txt"), "versioned three\n");

    // A link in the workspace to a file of another checkout: the server
    // follows it, and names the file by the link. All of it is refused.
    let sibling = served.root.parent().unwrap().join("sibling");
    std::fs::create_dir(&sibling).unwrap();
    let theirs = sibling.join("theirs.txt");
    std::fs::write(&theirs, "versioned, but theirs\n").unwrap();
    let link = served.root.join("link.txt");
    std::os::unix::fs::symlink(&theirs, &link).unwrap();
    let (said, notice) = rename_by_keys(&view, 1, "reached", cx);
    assert_eq!(
        (said, notice),
        (
            None,
            Some(format!(
                "Not renamed: {} leads to {}, outside the worktree.",
                link.display(),
                theirs.display()
            ))
        )
    );
    assert_eq!(std::fs::read_to_string(&theirs).unwrap(), "versioned, but theirs\n");
    assert_eq!(text_of(&view, cx), "versioned - one\n");
    assert_eq!(text_of(&behind, cx), "versioned two\n");
    assert_eq!(served.on_disk("c.txt"), "versioned three\n");
}

/// A server's answer to a rename: `new` put for the first three columns
/// of a line of each of these files of the workspace, or of anywhere.
fn answer(served: &Served, places: &[(&str, u64)]) -> serde_json::Value {
    use serde_json::json;
    let mut changes = serde_json::Map::new();
    for (name, line) in places {
        let uri = tempest_ui::lsp::file_uri(&served.root.join(name).to_string_lossy());
        let edits = changes.entry(uri).or_insert_with(|| json!([]));
        edits.as_array_mut().unwrap().push(json!({
            "range": {
                "start": { "line": line, "character": 0 },
                "end": { "line": line, "character": 3 },
            },
            "newText": "new",
        }));
    }
    json!({ "changes": changes })
}

/// How the editors stand now: what a server asked now would answer for.
fn stand(view: &Entity<EditorView>, cx: &mut VisualTestContext) -> super::Asked {
    view.update(cx, |view, cx| view.asked_now(cx)).unwrap()
}

/// Make a server's answer, asked for when the editors stood as `asked`.
fn make(
    view: &Entity<EditorView>,
    edit: serde_json::Value,
    asked: super::Asked,
    cx: &mut VisualTestContext,
) -> Result<(usize, usize, usize), crate::workspace_edit::Failed> {
    let outcome = Rc::new(RefCell::new(None));
    let (own, out) = (view.downgrade(), outcome.clone());
    cx.update(|window, cx| {
        window
            .spawn(cx, async move |cx| {
                let made = super::make_workspace_edit(own, edit, asked, cx).await;
                *out.borrow_mut() = Some(made);
            })
            .detach()
    });
    eventually(cx, "the change is made or refused", |_| outcome.borrow().is_some());
    outcome.take().unwrap()
}

/// Tell the editor's server of its text now, not a moment later.
fn tell_server(view: &Entity<EditorView>, cx: &mut VisualTestContext) {
    view.update(cx, |view, cx| {
        if let (Some(sync), Content::Ready(state)) = (&view.sync, &view.content) {
            sync.flush(&state.read(cx).value());
        }
    });
}

#[gpui_kit::test]
fn an_answer_is_made_only_where_every_file_is_as_the_server_knew_it(cx: &mut TestAppContext) {
    let Some(served) = served() else {
        eprintln!("skipped: python3 is not installed");
        return;
    };
    let refused = |why: &str| Err(crate::workspace_edit::Failed::from(why.to_owned()));
    let (view, cx) = served.window(cx, "a.txt", "old one\nold again\n");
    let open = served.file("b.txt", "old two\n");
    served.file("c.txt", "old three\n");
    let behind = served.behind(cx, &open, true);
    let type_in = |text: &str, cx: &mut VisualTestContext| {
        behind.update_in(cx, |view, window, cx| view.apply_server_text(text, window, cx));
        cx.run_until_parked();
    };
    let all = [("a.txt", 0), ("b.txt", 0), ("c.txt", 0)];
    let untouched = |cx: &mut VisualTestContext| {
        assert_eq!(text_of(&view, cx), "old one\nold again\n");
        assert_eq!(served.on_disk("c.txt"), "old three\n");
    };

    // Typed in the other open file while the server was answering: its
    // places are in the text as it was, and are not put on the new one.
    let asked = stand(&view, cx);
    type_in("an old two\n", cx);
    assert_eq!(
        make(&view, answer(&served, &all), asked, cx),
        refused("b.txt was changed meanwhile")
    );
    assert_eq!(text_of(&behind, cx), "an old two\n");
    untouched(cx);

    // Typed and typed back, the server told of each: the text is the
    // same, but the answer may be about the one in between.
    let asked = stand(&view, cx);
    type_in("an older two\n", cx);
    tell_server(&behind, cx);
    type_in("an old two\n", cx);
    tell_server(&behind, cx);
    assert_eq!(
        make(&view, answer(&served, &all), asked, cx),
        refused("b.txt was changed meanwhile")
    );
    assert_eq!(text_of(&behind, cx), "an old two\n");
    untouched(cx);

    // A file of another checkout, named outright.
    let theirs = served.root.parent().unwrap().join("theirs.txt");
    std::fs::write(&theirs, "old, but theirs\n").unwrap();
    let asked = stand(&view, cx);
    let reaching = answer(&served, &[("a.txt", 0), ("../theirs.txt", 0), ("c.txt", 0)]);
    let made = make(&view, reaching, asked, cx).unwrap_err();
    assert!(made.why.ends_with(&format!("{}, outside the worktree", theirs.display())), "{made:?}");
    assert_eq!(std::fs::read_to_string(&theirs).unwrap(), "old, but theirs\n");
    untouched(cx);

    // One file by two names, its own and a link's: the edits by both are
    // made, where the second would have undone the first.
    std::os::unix::fs::symlink(served.root.join("a.txt"), served.root.join("alias.txt")).unwrap();
    let asked = stand(&view, cx);
    let twice = answer(&served, &[("a.txt", 0), ("alias.txt", 1), ("c.txt", 0)]);
    assert_eq!(make(&view, twice, asked, cx), Ok((3, 2, 1)));
    assert_eq!(text_of(&view, cx), "new one\nnew again\n");
    assert_eq!(served.on_disk("c.txt"), "new three\n");
    assert_eq!(text_of(&behind, cx), "an old two\n");

    // Closed while the server was answering: what it answered for may
    // never have been saved, and is not what is on disk.
    let asked = stand(&view, cx);
    drop(behind);
    cx.update(|_, _| {});
    cx.run_until_parked();
    let after = answer(&served, &[("b.txt", 0), ("c.txt", 0)]);
    assert_eq!(make(&view, after, asked, cx), refused("b.txt was closed meanwhile"));
    assert_eq!(served.on_disk("b.txt"), "old two\n");
    assert_eq!(served.on_disk("c.txt"), "new three\n");
}

#[gpui_kit::test]
fn a_file_in_two_tabs_is_still_followed_when_one_is_closed(cx: &mut TestAppContext) {
    let Some(served) = served() else {
        eprintln!("skipped: python3 is not installed");
        return;
    };
    let (view, cx) = served.window(cx, "a.txt", "def one\n");
    let second = served.behind(cx, &served.root.join("a.txt"), true);
    drop(second);
    cx.update(|_, _| {});
    cx.run_until_parked();
    // The tab that is left is typed in; its server hears of it.
    cursor_to(&view, 8, cx);
    cx.simulate_input("def two\n");
    run(&view, "editor.go-to-symbol", cx);
    eventually(cx, "the symbols are listed", |cx| !labels(&view, cx).is_empty());
    assert_eq!(labels(&view, cx), ["one", "two"]);
}

#[gpui_kit::test]
fn range_formatting_formats_only_the_selection_or_current_line(cx: &mut TestAppContext) {
    let Some(served) = served() else {
        eprintln!("skipped: python3 is not installed");
        return;
    };
    let (view, cx) = served.window(cx, "a.txt", "first line\nsecond line\nthird line\n");
    // Select only "second" on line 2 (bytes 11..17).
    view.update(cx, |view, cx| {
        if let Content::Ready(state) = &view.content {
            state.update(cx, |state, cx| state.set_selected_range(11..17, cx));
        }
    });
    run(&view, "editor.format-selection", cx);
    eventually(cx, "the selection is formatted", |cx| {
        text_of(&view, cx) == "first line\nSECOND line\nthird line\n"
    });
    assert!(view.read_with(cx, |view, _| view.is_dirty()));
    // Undoable in one step.
    cx.simulate_keystrokes(UNDO);
    assert_eq!(text_of(&view, cx), "first line\nsecond line\nthird line\n");

    // Empty selection formats the current line only.
    cursor_to(&view, 2, cx);
    run(&view, "editor.format-selection", cx);
    eventually(cx, "the current line is formatted", |cx| {
        text_of(&view, cx) == "FIRST LINE\nsecond line\nthird line\n"
    });
}

#[gpui_kit::test]
fn format_on_paste_formats_only_the_pasted_range(cx: &mut TestAppContext) {
    use tempest_core::config::{AppConfig, FormattingConfig};

    let Some(served) = served() else {
        eprintln!("skipped: python3 is not installed");
        return;
    };
    let settings = super::super::FormatSettings {
        config: AppConfig {
            formatting: Some(FormattingConfig {
                format_on_paste: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },
        repo: None,
        worktree_path: served.root.to_string_lossy().into_owned(),
    };
    let (view, cx) =
        served.window_with_settings(cx, "a.txt", "keep\nhere: \nkeep\n", Some(settings));
    cursor_to(&view, 11, cx);
    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("pasted bit".into()));
    cx.simulate_keystrokes(PASTE);
    eventually(cx, "the pasted range is formatted", |cx| {
        text_of(&view, cx) == "keep\nhere: PASTED BIT\nkeep\n"
    });
    // One undo reverts the format; a second reverts the paste.
    cx.simulate_keystrokes(UNDO);
    assert_eq!(text_of(&view, cx), "keep\nhere: pasted bit\nkeep\n");
    cx.simulate_keystrokes(UNDO);
    assert_eq!(text_of(&view, cx), "keep\nhere: \nkeep\n");

    // Multi-cursor paste formats only the pasted spans, leaves intervening
    // text untouched, and keeps every caret active.
    let (multi, cx) = served.window_with_settings(
        cx,
        "multi.txt",
        "top: \nuntouched middle\nbottom: \n",
        Some(super::super::FormatSettings {
            config: AppConfig {
                formatting: Some(FormattingConfig {
                    format_on_paste: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            },
            repo: None,
            worktree_path: served.root.to_string_lossy().into_owned(),
        }),
    );
    multi.update(cx, |view, cx| {
        if let Content::Ready(state) = &view.content {
            state.update(cx, |state, cx| {
                state.set_selected_range(5..5, cx);
                state.add_selection(31..31, cx);
            });
        }
    });
    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("bit".into()));
    cx.simulate_keystrokes(PASTE);
    eventually(cx, "both pasted spans are formatted independently", |cx| {
        text_of(&multi, cx) == "top: BIT\nuntouched middle\nbottom: BIT\n"
    });
    // Both carets survived formatting: typing inserts at both lines.
    cx.simulate_input("!");
    assert_eq!(text_of(&multi, cx), "top: BIT!\nuntouched middle\nbottom: BIT!\n");
    // Undo reverts the `!` typing, then the formatting in one step.
    cx.simulate_keystrokes(UNDO);
    assert_eq!(text_of(&multi, cx), "top: BIT\nuntouched middle\nbottom: BIT\n");
    cx.simulate_keystrokes(UNDO);
    assert_eq!(text_of(&multi, cx), "top: bit\nuntouched middle\nbottom: bit\n");

    // With formatOnPaste off (default), pasting leaves the text alone.
    let (plain, cx) = served.window(cx, "b.txt", "before ");
    cursor_to(&plain, 7, cx);
    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("raw".into()));
    cx.simulate_keystrokes(PASTE);
    cx.run_until_parked();
    std::thread::sleep(Duration::from_millis(100));
    cx.run_until_parked();
    assert_eq!(text_of(&plain, cx), "before raw");
}

#[gpui_kit::test]
fn format_on_type_formats_on_triggers_and_keeps_cursor_and_vim_insert(cx: &mut TestAppContext) {
    use tempest_core::config::{AppConfig, FormattingConfig};

    let Some(served) = served() else {
        eprintln!("skipped: python3 is not installed");
        return;
    };
    // An .editorconfig sets indent_size = 2 to verify newline on-type options.
    served.file(".editorconfig", "root = true\n[*]\nindent_size = 2\n");
    let settings = |vim: bool| super::super::FormatSettings {
        config: AppConfig {
            monaco_vim_mode: vim.then_some(true),
            formatting: Some(FormattingConfig { format_on_type: Some(true), ..Default::default() }),
            ..Default::default()
        },
        repo: None,
        worktree_path: served.root.to_string_lossy().into_owned(),
    };

    let (view, cx) = served.window_with_settings(cx, "a.txt", "", Some(settings(false)));
    cx.simulate_input("let x=1");
    cx.run_until_parked();
    assert_eq!(text_of(&view, cx), "let x=1", "non-trigger leaves text as typed");

    // Typing `;` triggers onTypeFormatting, adding spaces around `=` and
    // advancing the cursor past `;`.
    cx.simulate_input(";");
    eventually(cx, "on-type formatting ran on `;`", |cx| text_of(&view, cx) == "let x = 1;");
    cx.simulate_input(" ok");
    assert_eq!(text_of(&view, cx), "let x = 1; ok");

    // Pressing Enter triggers `\n` formatting with the .editorconfig indent_size.
    cx.simulate_keystrokes("enter");
    eventually(cx, "on-type formatting indented the new line", |cx| {
        text_of(&view, cx) == "let x = 1; ok\n  "
    });
    cx.simulate_input("y");
    assert_eq!(text_of(&view, cx), "let x = 1; ok\n  y");

    // In Vim Insert mode, format-on-type runs and keeps Insert mode active.
    let (vim_view, cx) = served.window_with_settings(cx, "b.txt", "", Some(settings(true)));
    cx.simulate_keystrokes("i");
    cx.simulate_input("a=2;");
    eventually(cx, "on-type formatting ran in vim insert mode", |cx| {
        text_of(&vim_view, cx) == "a = 2;"
    });
    assert_eq!(
        vim_view.read_with(cx, |view, _| view.vim.as_ref().map(|v| v.mode())),
        Some(tempest_core::vim::Mode::Insert)
    );
    cx.simulate_input("!");
    assert_eq!(text_of(&vim_view, cx), "a = 2;!");
}

#[gpui_kit::test]
fn undo_and_redo_do_not_trigger_on_type_formatting(cx: &mut TestAppContext) {
    use tempest_core::config::{AppConfig, FormattingConfig};

    let Some(served) = served() else {
        eprintln!("skipped: python3 is not installed");
        return;
    };
    let settings = super::super::FormatSettings {
        config: AppConfig {
            formatting: Some(FormattingConfig { format_on_type: Some(true), ..Default::default() }),
            ..Default::default()
        },
        repo: None,
        worktree_path: served.root.to_string_lossy().into_owned(),
    };
    let (view, cx) = served.window_with_settings(cx, "a.txt", "a=1;", Some(settings));

    // Undoing on an empty stack must not suppress a subsequent real trigger.
    cx.simulate_keystrokes(UNDO);
    cx.run_until_parked();

    // Delete `;`, then undo to reinsert `;` via history replay: on-type
    // formatting must not fire, and the redo stack must stay intact.
    cursor_to(&view, 4, cx);
    cx.simulate_keystrokes("backspace");
    assert_eq!(text_of(&view, cx), "a=1");
    cx.simulate_keystrokes(UNDO);
    cx.run_until_parked();
    std::thread::sleep(Duration::from_millis(120));
    cx.run_until_parked();
    assert_eq!(text_of(&view, cx), "a=1;");

    // Redo still works because no extra formatting undo step was pushed.
    cx.simulate_keystrokes(REDO);
    assert_eq!(text_of(&view, cx), "a=1");

    // Now typing `;` for real triggers on-type formatting.
    cx.simulate_input(";");
    eventually(cx, "real typed semicolon still formats", |cx| text_of(&view, cx) == "a = 1;");
}

#[gpui_kit::test]
fn format_document_is_undoable_and_preserves_live_selection(cx: &mut TestAppContext) {
    use tempest_core::config::AppConfig;

    let Some(served) = served() else {
        eprintln!("skipped: python3 is not installed");
        return;
    };
    let settings = super::super::FormatSettings {
        config: AppConfig::default(),
        repo: None,
        worktree_path: served.root.to_string_lossy().into_owned(),
    };
    let (view, cx) =
        served.window_with_settings(cx, "a.txt", "first line\nsecond line\n", Some(settings));
    view.update(cx, |view, cx| {
        if let Content::Ready(state) = &view.content {
            state.update(cx, |state, cx| state.set_selected_range(11..17, cx));
        }
    });
    run(&view, "editor.format-document", cx);
    eventually(cx, "document is formatted", |cx| text_of(&view, cx) == "FIRST LINE\nsecond line\n");
    // Live selection on the untouched second line is preserved.
    let selected = view.read_with(cx, |view, cx| match &view.content {
        Content::Ready(state) => state.read(cx).selected_text().to_string(),
        _ => String::new(),
    });
    assert_eq!(selected, "second");
    // Format Document is undoable in one step.
    cx.simulate_keystrokes(UNDO);
    assert_eq!(text_of(&view, cx), "first line\nsecond line\n");
}
