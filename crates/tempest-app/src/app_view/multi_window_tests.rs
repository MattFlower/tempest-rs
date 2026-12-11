//! App-harness tests for multi-window support, shared `AppCore` ownership,
//! one-owner enforcement, moving tabs across windows (including hosted
//! terminals, dirty editors, and live browser views), attention routing,
//! window close/quit behavior, and multi-window session persistence.

use std::time::Duration;

use gpui_kit::{AnyWindowHandle, AppContext, Entity, TestAppContext, VisualTestContext};
use tempest_core::attention::Effect;
use tempest_core::config::Paths;
use tempest_core::pane::{Pane, PaneNode, PaneTab};
use tempest_core::session_state::SessionStateStore;
use tempest_core::types::PaneTabKind;

use super::test_support::{add_second_worktree, app_on_repo, eventually};
use super::{AppCore, AppView, WindowInit};

fn window_handles_and_views(
    core: &Entity<AppCore>,
    cx: &mut VisualTestContext,
) -> Vec<(String, AnyWindowHandle, Entity<AppView>)> {
    core.read_with(cx, |core, _| {
        core.windows
            .iter()
            .filter_map(|w| Some((w.id.clone(), w.handle, w.view.upgrade()?)))
            .collect()
    })
}

fn wait_for_window_count(
    core: &Entity<AppCore>,
    expected: usize,
    cx: &mut VisualTestContext,
) -> Vec<(String, AnyWindowHandle, Entity<AppView>)> {
    eventually(cx, &format!("{expected} windows open"), |cx| {
        core.read_with(cx, |core, _| core.windows.len() == expected)
    });
    window_handles_and_views(core, cx)
}

#[gpui_kit::test]
fn two_windows_open_on_different_worktrees_with_independent_state_and_no_doubled_loops(
    cx: &mut TestAppContext,
) {
    let (scratch, view1, cx) = app_on_repo(cx);
    let wt_a = scratch.worktree.clone();
    let wt_b = add_second_worktree(&scratch, "feature-b", &view1, cx);
    let core = view1.read_with(cx, |app, _| app.core.clone());

    let loops_before = core.read_with(cx, |c, _| c.background_loops_started);
    assert_eq!(loops_before, 1, "AppCore starts background loops exactly once");

    // Open a second window via the `window.new` command.
    view1.update_in(cx, |app, window, cx| app.run_command("window.new", window, cx));
    let windows = wait_for_window_count(&core, 2, cx);
    let (_, handle2, view2) = windows[1].clone();

    // Both windows share the exact same process-wide AppCore and did not restart loops.
    assert_eq!(view2.read_with(cx, |app, _| app.core.entity_id()), core.entity_id());
    assert_eq!(
        core.read_with(cx, |c, _| c.background_loops_started),
        1,
        "opening a second window must not start duplicate background loops"
    );

    // Window 1 stays on worktree A, Window 2 picks free worktree B.
    assert_eq!(view1.read_with(cx, |app, _| app.selected.clone()), Some(wt_a.clone()));
    assert_eq!(view2.read_with(cx, |app, _| app.selected.clone()), Some(wt_b.clone()));

    // Sidebar and overlays are independent per window.
    let w1_sidebar_before = view1.read_with(cx, |app, _| app.sidebar_visible);
    let _ = cx.update_window(handle2, |_, window, cx| {
        view2.update(cx, |app, cx| {
            app.run_command("toggle-sidebar", window, cx);
            app.run_command("worktree-manager", window, cx);
        });
    });
    cx.run_until_parked();

    assert_eq!(
        view1.read_with(cx, |app, _| app.sidebar_visible),
        w1_sidebar_before,
        "toggling sidebar in Window 2 must not alter Window 1"
    );
    assert_ne!(view2.read_with(cx, |app, _| app.sidebar_visible), w1_sidebar_before);
    assert!(view2.read_with(cx, |app, _| app.managing.is_some()));
    assert!(view1.read_with(cx, |app, _| app.managing.is_none()));
}

#[gpui_kit::test]
fn one_owner_enforced_for_worktrees_files_and_singleton_settings(cx: &mut TestAppContext) {
    let (scratch, view1, cx) = app_on_repo(cx);
    let wt_a = scratch.worktree.clone();
    let wt_b = add_second_worktree(&scratch, "feature-b", &view1, cx);
    let core = view1.read_with(cx, |app, _| app.core.clone());

    view1.update_in(cx, |app, window, cx| app.run_command("window.new", window, cx));
    let windows = wait_for_window_count(&core, 2, cx);
    let (_, handle2, view2) = windows[1].clone();
    assert_eq!(view1.read_with(cx, |app, _| app.selected.clone()), Some(wt_a.clone()));
    assert_eq!(view2.read_with(cx, |app, _| app.selected.clone()), Some(wt_b.clone()));

    // 1. Selecting worktree A from Window 2 must NOT duplicate it into Window 2.
    let _ = cx.update_window(handle2, |_, window, cx| {
        view2.update(cx, |app, cx| app.select_worktree(&wt_a, window, cx));
    });
    cx.run_until_parked();
    assert_eq!(
        view2.read_with(cx, |app, _| app.selected.clone()),
        Some(wt_b.clone()),
        "Window 2 must not steal or duplicate worktree A while Window 1 owns it"
    );
    assert_eq!(
        core.read_with(cx, |c, _| c
            .windows
            .iter()
            .filter(|w| !w.detached && w.worktree.as_deref() == Some(wt_a.as_str()))
            .count()),
        1
    );

    // 2. Open notes.txt in Window 1 and pop it out into a detached Window 3.
    let file = format!("{wt_a}/notes.txt");
    view1.update_in(cx, |app, window, cx| app.open_file(&file, None, None, window, cx));
    cx.run_until_parked();
    view1.update_in(cx, |app, window, cx| app.run_command("tab.move-to-new-window", window, cx));
    let windows = wait_for_window_count(&core, 3, cx);
    let (_, _, view3) = windows[2].clone();
    assert!(view3.read_with(cx, |app, _| app.detached));

    // Re-opening notes.txt from Window 1 must NOT create a second editor tab in Window 1.
    view1.update_in(cx, |app, window, cx| app.open_file(&file, None, None, window, cx));
    cx.run_until_parked();
    let w1_has_file = view1.read_with(cx, |app, cx| {
        app.current_tree(cx).is_some_and(|(_, tree)| {
            tree.all_panes()
                .iter()
                .flat_map(|p| p.tabs.iter())
                .any(|t| t.editor_file_path.as_deref() == Some(file.as_str()))
        })
    });
    assert!(!w1_has_file, "file already open in detached Window 3 must not duplicate in Window 1");

    // 3. Settings stays a single window across the process.
    view1.update_in(cx, |app, window, cx| app.run_command("open-settings", window, cx));
    cx.run_until_parked();
    assert!(view1.read_with(cx, |app, _| app.settings_open));
    let _ = cx.update_window(handle2, |_, window, cx| {
        view2.update(cx, |app, cx| app.run_command("open-settings", window, cx));
    });
    cx.run_until_parked();
    assert!(view1.read_with(cx, |app, _| app.settings_open));
    assert!(
        !view2.read_with(cx, |app, _| app.settings_open),
        "Settings must remain a single window owned by Window 1"
    );
}

#[gpui_kit::test]
fn move_dirty_editor_to_new_window_preserves_unsaved_changes_and_prompts_before_closing(
    cx: &mut TestAppContext,
) {
    let (scratch, view1, cx) = app_on_repo(cx);
    let core = view1.read_with(cx, |app, _| app.core.clone());
    let file = format!("{}/notes.txt", scratch.worktree);

    view1.update_in(cx, |app, window, cx| app.open_file(&file, None, None, window, cx));
    eventually(cx, "editor is ready", |cx| {
        core.read_with(cx, |core, cx| core.editors.values().any(|ed| ed.read(cx).is_ready()))
    });

    let (editor_tab_id, editor_entity) = core.read_with(cx, |core, _| {
        let (id, ed) = core.editors.iter().next().unwrap();
        (id.clone(), ed.clone())
    });

    // Make unsaved edits in Window 1.
    view1.update_in(cx, |_app, window, cx| {
        editor_entity.update(cx, |ed, cx| {
            ed.set_text_for_test("unsaved multi-window edit\n", window, cx);
        });
    });
    assert!(editor_entity.read_with(cx, |ed, _| ed.is_dirty()));

    // Move the dirty editor tab into a new detached window.
    view1.update_in(cx, |app, window, cx| app.run_command("tab.move-to-new-window", window, cx));
    let windows = wait_for_window_count(&core, 2, cx);
    let (_, handle2, view2) = windows[1].clone();

    // Draw Window 2 so EditorView rebinds its attached_window cleanly.
    let _ = cx.update_window(handle2, |_, window, cx| window.draw(cx).clear(cx));

    // Exact same EditorView survives with dirty flag and unsaved text intact.
    core.read_with(cx, |core, cx| {
        let ed = core.editors.get(&editor_tab_id).expect("editor entity survives move");
        assert_eq!(ed.entity_id(), editor_entity.entity_id());
        assert!(ed.read(cx).is_dirty(), "dirty flag must survive move to new window");
        assert_eq!(ed.read(cx).text_for_test(cx).as_deref(), Some("unsaved multi-window edit\n"));
    });

    // Attempting to close detached Window 2 with a dirty editor prompts first (returns false).
    let allow_immediate = cx
        .update_window(handle2, |_, window, cx| {
            view2.update(cx, |app, cx| app.handle_window_should_close(window, cx))
        })
        .unwrap();
    assert!(!allow_immediate, "closing a detached window with a dirty editor must prompt first");
    assert_eq!(core.read_with(cx, |c, _| c.window_count()), 2);

    // Cancel keeps Window 2 and its dirty editor open.
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    assert_eq!(core.read_with(cx, |c, _| c.window_count()), 2);
    assert!(core.read_with(cx, |c, _| c.editors.contains_key(&editor_tab_id)));

    // Confirming "Close Window" closes Window 2, drops its editor entity, and leaves Window 1 open.
    let allow_second = cx
        .update_window(handle2, |_, window, cx| {
            view2.update(cx, |app, cx| app.handle_window_should_close(window, cx))
        })
        .unwrap();
    assert!(!allow_second);
    cx.simulate_prompt_answer("Close Window");
    wait_for_window_count(&core, 1, cx);
    assert!(!core.read_with(cx, |c, _| c.editors.contains_key(&editor_tab_id)));
    assert!(!core.read_with(cx, |c, _| c.quitting));
}

#[gpui_kit::test]
fn move_hosted_terminal_between_windows_never_starts_program_a_second_time(
    cx: &mut TestAppContext,
) {
    use crate::host_fs::test_support::ScratchHost;
    use tempest_term::hosted::SessionHost;

    let Some(host) = ScratchHost::start("multiwin-hosted") else {
        eprintln!("skipped: hc is not installed");
        return;
    };

    let (scratch, view1, cx) = app_on_repo(cx);
    let wt = scratch.worktree.clone();
    let core = view1.read_with(cx, |app, _| app.core.clone());

    // Script that records every startup in `starts.log` and stays alive waiting on stdin.
    let counter_file = scratch._dir.path().canonicalize().unwrap().join("starts.log");
    let script_file = scratch._dir.path().canonicalize().unwrap().join("count_starts.sh");
    std::fs::write(
        &script_file,
        format!("#!/bin/sh\necho START >> '{}'\nread _line\n", counter_file.display()),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script_file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    // Wire the scratch herdr-core SessionHost and point Claude launch at our counter script.
    let session_host = SessionHost::from_client(host.client.clone());
    core.update(cx, |core, _| {
        core.host = Some(session_host.clone());
        core.config.claude_path = Some(script_file.to_string_lossy().into_owned());
    });

    // Add an agent tab (the tab we will move) in Window 1 and draw so it spawns in hc.
    let (pane_id, moved_tab_id, moved_term_id) = view1.update_in(cx, |app, window, cx| {
        let pane_id = app.current_pane(cx).unwrap().id.clone();
        let mut tab = PaneTab::new(PaneTabKind::Claude, "Counted");
        let term_id = uuid::Uuid::new_v4().to_string();
        tab.terminal_id = Some(term_id.clone());
        let tab_id = tab.id.clone();
        app.add_tab(&pane_id, tab, window, cx);
        (pane_id, tab_id, term_id)
    });
    cx.update(|window, cx| window.draw(cx).clear(cx));

    // Wait for the hosted program to start once.
    eventually(cx, "hosted program started once", |_| {
        std::fs::read_to_string(&counter_file).ok().is_some_and(|s| s.lines().count() == 1)
    });

    // Move the hosted terminal tab out into a new detached Window 2.
    let moved = core.update(cx, |core, cx| {
        let wid1 = core.windows[0].id.clone();
        core.move_tab_to_new_window(&wid1, &pane_id, &moved_tab_id, None, cx)
    });
    assert!(moved);
    let windows = wait_for_window_count(&core, 2, cx);
    let (wid1, handle1, _view1) = windows[0].clone();
    let (wid2, handle2, _view2) = windows[1].clone();

    // Draw Window 2 so it attaches a fresh TerminalView to the EXISTING hc session.
    let _ = cx.update_window(handle2, |_, window, cx| window.draw(cx).clear(cx));
    eventually(cx, "Window 2 attached to hosted terminal", |cx| {
        core.read_with(cx, |c, _| c.terminals.contains_key(&(wt.clone(), moved_term_id.clone())))
    });
    // Give any erroneous respawn plenty of time to show up if it happened.
    std::thread::sleep(Duration::from_millis(250));
    cx.run_until_parked();
    let starts_after_popout = std::fs::read_to_string(&counter_file).unwrap();
    assert_eq!(
        starts_after_popout.lines().count(),
        1,
        "moving hosted terminal to new window must reattach, never start a second time"
    );

    // Move the hosted terminal tab BACK into Window 1 -> detached Window 2 auto-closes.
    let moved_back = core.update(cx, |core, cx| {
        let detached_pane = core
            .window_by_id(&wid2)
            .and_then(|w| w.detached_tree.as_ref())
            .and_then(|t| t.all_panes().first().map(|p| p.id.clone()))
            .unwrap();
        core.move_tab_between_windows(
            &wid2,
            &detached_pane,
            &moved_tab_id,
            &wid1,
            None,
            None,
            None,
            cx,
        )
    });
    assert!(moved_back);
    wait_for_window_count(&core, 1, cx);
    let _ = cx.update_window(handle1, |_, window, cx| window.draw(cx).clear(cx));
    eventually(cx, "Window 1 reattached to hosted terminal", |cx| {
        core.read_with(cx, |c, _| c.terminals.contains_key(&(wt.clone(), moved_term_id.clone())))
    });
    std::thread::sleep(Duration::from_millis(250));
    cx.run_until_parked();
    let starts_after_return = std::fs::read_to_string(&counter_file).unwrap();
    assert_eq!(
        starts_after_return.lines().count(),
        1,
        "moving hosted terminal back into Window 1 must never start a second time"
    );

    // Clean up hosted terminal in scratch hc.
    let _ = session_host.close(&moved_term_id);
}

#[gpui_kit::test]
fn move_tab_between_windows_rejects_different_worktree_and_merges_same_worktree(
    cx: &mut TestAppContext,
) {
    let (scratch, view1, cx) = app_on_repo(cx);
    let wt_a = scratch.worktree.clone();
    let _wt_b = add_second_worktree(&scratch, "feature-b", &view1, cx);
    let core = view1.read_with(cx, |app, _| app.core.clone());

    // Window 2 opens on worktree B.
    view1.update_in(cx, |app, window, cx| app.run_command("window.new", window, cx));
    let windows = wait_for_window_count(&core, 2, cx);
    let wid1 = windows[0].0.clone();
    let wid2 = windows[1].0.clone();

    // Add a second tab in Window 1 and pop it out into detached Window 3 (on worktree A).
    let (pane_id, tab_id) = view1.update_in(cx, |app, window, cx| {
        let pane_id = app.current_pane(cx).unwrap().id.clone();
        let tab = PaneTab::new(PaneTabKind::Shell, "Popout");
        let tab_id = tab.id.clone();
        app.add_tab(&pane_id, tab, window, cx);
        (pane_id, tab_id)
    });
    assert!(core.update(cx, |core, cx| {
        core.move_tab_to_new_window(&wid1, &pane_id, &tab_id, None, cx)
    }));
    let windows = wait_for_window_count(&core, 3, cx);
    let wid3 = windows[2].0.clone();
    let w3_pane_id = core.read_with(cx, |c, _| {
        c.window_by_id(&wid3).unwrap().detached_tree.as_ref().unwrap().all_panes()[0].id.clone()
    });

    // Moving from Window 3 (worktree A) into Window 2 (worktree B) must be rejected.
    let cross_wt = core.update(cx, |core, cx| {
        core.move_tab_between_windows(&wid3, &w3_pane_id, &tab_id, &wid2, None, None, None, cx)
    });
    assert!(!cross_wt, "moving a tab onto a window with a different worktree must be refused");
    assert_eq!(core.read_with(cx, |c, _| c.window_count()), 3);

    // Moving from Window 3 (worktree A) back into Window 1 (worktree A) succeeds and closes Window 3.
    let same_wt = core.update(cx, |core, cx| {
        core.move_tab_between_windows(&wid3, &w3_pane_id, &tab_id, &wid1, None, None, None, cx)
    });
    assert!(same_wt);
    wait_for_window_count(&core, 2, cx);
    assert!(core.read_with(cx, |c, _| {
        c.trees.get(&wt_a).is_some_and(|tree| tree.find_pane_by_tab_id(&tab_id).is_some())
    }));
}

#[gpui_kit::test]
fn move_browser_tab_to_new_window_preserves_entity_and_url(cx: &mut TestAppContext) {
    let (_scratch, view1, cx) = app_on_repo(cx);
    let core = view1.read_with(cx, |app, _| app.core.clone());

    let (pane_id, tab_id) = view1.update_in(cx, |app, window, cx| {
        let pane_id = app.current_pane(cx).unwrap().id.clone();
        let mut tab = PaneTab::new(PaneTabKind::Browser, "Example");
        tab.browser_url = Some("https://example.com".to_owned());
        let tab_id = tab.id.clone();
        app.add_tab(&pane_id, tab, window, cx);
        (pane_id, tab_id)
    });
    cx.update(|window, cx| window.draw(cx).clear(cx));

    let browser_before = core.read_with(cx, |c, _| {
        c.browsers.get(&tab_id).expect("browser view created in Window 1").entity_id()
    });

    assert!(core.update(cx, |core, cx| {
        let wid1 = core.windows[0].id.clone();
        core.move_tab_to_new_window(&wid1, &pane_id, &tab_id, None, cx)
    }));
    let windows = wait_for_window_count(&core, 2, cx);
    let (_, handle2, _) = windows[1].clone();
    let _ = cx.update_window(handle2, |_, window, cx| window.draw(cx).clear(cx));

    core.read_with(cx, |c, _| {
        let after = c.browsers.get(&tab_id).expect("browser entity must survive move");
        assert_eq!(after.entity_id(), browser_before, "same BrowserView entity must be reused");
        let detached_tab = c.windows[1]
            .detached_tree
            .as_ref()
            .and_then(|t| t.find_pane_by_tab_id(&tab_id))
            .and_then(|p| p.tabs.iter().find(|t| t.id == tab_id))
            .expect("browser tab present in detached Window 2");
        assert_eq!(detached_tab.browser_url.as_deref(), Some("https://example.com"));
    });
}

#[gpui_kit::test]
fn attention_routes_to_owning_window_and_never_doubles_notifications(cx: &mut TestAppContext) {
    let (scratch, view1, cx) = app_on_repo(cx);
    let wt_a = scratch.worktree.clone();
    let wt_b = add_second_worktree(&scratch, "feature-b", &view1, cx);
    let core = view1.read_with(cx, |app, _| app.core.clone());

    view1.update_in(cx, |app, window, cx| app.run_command("window.new", window, cx));
    let windows = wait_for_window_count(&core, 2, cx);
    let (wid1, _, _view1) = windows[0].clone();
    let (wid2, handle2, view2) = windows[1].clone();

    // Put a second shell tab in Window 2 so we can verify click-through selects the exact tab.
    let t2_id = cx
        .update_window(handle2, |_, window, cx| {
            view2.update(cx, |app, cx| {
                let pane_id = app.current_pane(cx).unwrap().id.clone();
                let first_id = app.current_pane(cx).unwrap().tabs[0].id.clone();
                let mut target = PaneTab::new(PaneTabKind::Claude, "Claude B");
                let term_id = uuid::Uuid::new_v4().to_string();
                target.terminal_id = Some(term_id.clone());
                app.add_tab(&pane_id, target, window, cx);
                // Select the first tab so `target` is NOT currently selected/visible.
                app.select_tab(&pane_id, &first_id, window, cx);
                term_id
            })
        })
        .unwrap();
    cx.run_until_parked();

    let _ = wt_b;
    // Mark Window 1 active and Window 2 inactive, then report a notification on `t2_id`.
    core.update(cx, |core, cx| {
        core.update_window_visibility(&wid1, true, vec![], cx);
        core.update_window_visibility(&wid2, false, vec![], cx);
        core.performed_effects.clear();
        core.terminal_notification(&t2_id, "Waiting for input", Some("Window 2"), cx);
    });
    cx.run_until_parked();

    // Exactly ONE notification effect must be emitted (never doubled because 2 windows exist).
    let notify_count = core.read_with(cx, |c, _| {
        c.performed_effects.iter().filter(|e| matches!(e, Effect::Notify(_))).count()
    });
    assert_eq!(notify_count, 1, "two open windows must emit exactly one notification");

    // Clicking the notification routes directly to Window 2 and focuses `t2_id`, leaving Window 1 on wt_a.
    core.update(cx, |core, cx| {
        core.focus_terminal_from_notification(Some(t2_id.clone()), cx);
    });
    cx.run_until_parked();

    assert_eq!(view1.read_with(cx, |app, _| app.selected.clone()), Some(wt_a));
    let w2_selected_term = view2.read_with(cx, |app, cx| {
        app.current_pane(cx)
            .and_then(|pane| pane.selected_tab())
            .and_then(|tab| tab.terminal_id.clone())
    });
    assert_eq!(
        w2_selected_term,
        Some(t2_id),
        "notification click-through must focus the terminal in its owning window"
    );
}

#[gpui_kit::test]
fn session_state_persists_and_restores_multiple_windows_preserving_unknown_keys(
    cx: &mut TestAppContext,
) {
    let (scratch, view1, cx) = app_on_repo(cx);
    let wt_a = scratch.worktree.clone();
    let wt_b = add_second_worktree(&scratch, "feature-b", &view1, cx);
    let core = view1.read_with(cx, |app, _| app.core.clone());

    // Inject an unknown top-level key into session-state.json and reload the store so we
    // prove unknown keys survive multi-window saves.
    let session_file = Paths::new(&scratch.config).session_state_file();
    std::fs::write(
        &session_file,
        serde_json::json!({
            "version": 1,
            "selectedWorkspacePath": wt_a,
            "workspaces": {},
            "customFutureKey": { "keep": true }
        })
        .to_string(),
    )
    .unwrap();
    core.update(cx, |core, _| {
        let mut store = SessionStateStore::new(&Paths::new(&scratch.config));
        store.load();
        core.session = Some(store);
    });

    // Open Window 2 on worktree B, and detach a tab from Window 1 into Window 3.
    view1.update_in(cx, |app, window, cx| app.run_command("window.new", window, cx));
    wait_for_window_count(&core, 2, cx);

    let (pane_id, tab_id) = view1.update_in(cx, |app, window, cx| {
        let pane_id = app.current_pane(cx).unwrap().id.clone();
        let tab = PaneTab::new(PaneTabKind::Shell, "Detached Shell");
        let tab_id = tab.id.clone();
        app.add_tab(&pane_id, tab, window, cx);
        (pane_id, tab_id)
    });
    assert!(core.update(cx, |core, cx| {
        let wid1 = core.windows[0].id.clone();
        core.move_tab_to_new_window(&wid1, &pane_id, &tab_id, None, cx)
    }));
    wait_for_window_count(&core, 3, cx);

    // Flush session-state.json synchronously via SessionStateStore.
    core.update(cx, |core, cx| {
        core.sync_session_windows(cx);
        if let Some(session) = &mut core.session {
            session.flush().unwrap();
        }
    });

    let raw: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&session_file).unwrap()).unwrap();
    assert_eq!(raw["version"], 1);
    assert!(raw["selectedWorkspacePath"].is_string());
    assert!(raw["workspaces"].is_object());
    assert_eq!(raw["customFutureKey"]["keep"], true, "unknown keys must never be dropped");
    let saved_windows = raw["windows"].as_array().expect("windows array persisted");
    assert_eq!(saved_windows.len(), 3, "2 primary + 1 detached window persisted");
    assert_eq!(saved_windows.iter().filter(|w| w["detached"] == true).count(), 1);

    // Now simulate a fresh app launch on the same Paths: verify all 3 windows restore!
    let paths = Paths::new(&scratch.config);
    let fresh_core = cx.update(|_, cx| cx.new(|cx| AppCore::new(paths, false, cx)));
    let _fresh_win = cx.update(|_, cx| {
        gpui_kit::open_window(Default::default(), cx, |window, cx| {
            cx.new(|cx| AppView::with_core(fresh_core.clone(), WindowInit::initial(), window, cx))
        })
        .unwrap()
    });
    eventually(cx, "fresh launch restored all 3 windows", |cx| {
        fresh_core.read_with(cx, |c, _| c.loaded && c.windows.len() == 3)
    });

    fresh_core.read_with(cx, |c, _| {
        let primaries: Vec<Option<&str>> =
            c.windows.iter().filter(|w| !w.detached).map(|w| w.worktree.as_deref()).collect();
        assert_eq!(primaries.len(), 2);
        assert!(primaries.contains(&Some(wt_a.as_str())));
        assert!(primaries.contains(&Some(wt_b.as_str())));

        let detached: Vec<_> = c.windows.iter().filter(|w| w.detached).collect();
        assert_eq!(detached.len(), 1);
        assert_eq!(detached[0].worktree.as_deref(), Some(wt_a.as_str()));
        assert!(
            detached[0].detached_tree.as_ref().is_some_and(|tree| tree
                .all_panes()
                .iter()
                .flat_map(|p| p.tabs.iter())
                .any(|t| t.label == "Detached Shell")),
            "detached tab must be restored into its detached window"
        );
    });
}

#[gpui_kit::test]
fn closing_one_of_two_windows_leaves_app_running_and_closing_last_quits(cx: &mut TestAppContext) {
    let (scratch, view1, cx) = app_on_repo(cx);
    let wt_b = add_second_worktree(&scratch, "feature-b", &view1, cx);
    let core = view1.read_with(cx, |app, _| app.core.clone());

    view1.update_in(cx, |app, window, cx| app.run_command("window.new", window, cx));
    let windows = wait_for_window_count(&core, 2, cx);
    let (_, handle2, view2) = windows[1].clone();

    // Closing Window 2 when 2 primary windows exist closes ONLY Window 2 without quitting.
    let allow_close_2 = cx
        .update_window(handle2, |_, window, cx| {
            let allow = view2.update(cx, |app, cx| app.handle_window_should_close(window, cx));
            if allow {
                window.remove_window();
            }
            allow
        })
        .unwrap();
    assert!(allow_close_2, "closing one of several primary windows should close immediately");
    cx.run_until_parked();
    assert_eq!(core.read_with(cx, |c, _| c.window_count()), 1);
    assert!(!core.read_with(cx, |c, _| c.quitting));
    assert!(
        core.read_with(cx, |c, _| c.trees.contains_key(&wt_b)),
        "closed primary window's worktree tree stays parked in AppCore"
    );

    // Closing the LAST window triggers request_quit (returns false and enters quitting).
    let allow_close_1 =
        view1.update_in(cx, |app, window, cx| app.handle_window_should_close(window, cx));
    assert!(!allow_close_1, "closing the last window must go through request_quit");
    assert!(core.read_with(cx, |c, _| c.quitting));
}

#[gpui_kit::test]
fn quitting_with_dirty_editor_in_last_detached_window_prompts_and_can_save(
    cx: &mut TestAppContext,
) {
    let (scratch, view1, cx) = app_on_repo(cx);
    let core = view1.read_with(cx, |app, _| app.core.clone());
    let file = format!("{}/notes.txt", scratch.worktree);

    view1.update_in(cx, |app, window, cx| app.open_file(&file, None, None, window, cx));
    eventually(cx, "editor is ready", |cx| {
        core.read_with(cx, |core, cx| core.editors.values().any(|ed| ed.read(cx).is_ready()))
    });
    let editor_entity = core.read_with(cx, |core, _| core.editors.values().next().unwrap().clone());
    view1.update_in(cx, |_app, window, cx| {
        editor_entity.update(cx, |ed, cx| ed.set_text_for_test("saved on quit\n", window, cx));
    });

    // Pop the dirty editor into detached Window 2, then close primary Window 1 so
    // detached Window 2 is now the LAST open window.
    view1.update_in(cx, |app, window, cx| app.run_command("tab.move-to-new-window", window, cx));
    let windows = wait_for_window_count(&core, 2, cx);
    let (_, handle1, _) = windows[0].clone();
    let (_, handle2, view2) = windows[1].clone();
    let closed_primary = cx
        .update_window(handle1, |_, window, cx| {
            let allow = view1.update(cx, |app, cx| app.handle_window_should_close(window, cx));
            if allow {
                window.remove_window();
            }
            allow
        })
        .unwrap();
    assert!(closed_primary);
    wait_for_window_count(&core, 1, cx);

    // Closing the last window (detached) routes through request_quit and prompts for dirty editors.
    let allow_last = cx
        .update_window(handle2, |_, window, cx| {
            view2.update(cx, |app, cx| app.handle_window_should_close(window, cx))
        })
        .unwrap();
    assert!(!allow_last);
    cx.run_until_parked();
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    assert!(!core.read_with(cx, |c, _| c.quitting), "Cancel must abort quit");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "one\ntwo\n");

    // Choosing "Save All and Quit" flushes the dirty buffer to disk.
    let _ = cx.update_window(handle2, |_, window, cx| {
        view2.update(cx, |app, cx| app.handle_window_should_close(window, cx))
    });
    cx.run_until_parked();
    cx.simulate_prompt_answer("Save All and Quit");
    eventually(cx, "dirty editor saved on quit", |_| {
        std::fs::read_to_string(&file).ok().as_deref() == Some("saved on quit\n")
    });
    assert!(!editor_entity.read_with(cx, |ed, _| ed.is_dirty()));
}

#[gpui_kit::test]
fn opening_file_from_detached_window_reuses_primary_and_parked_primary_editor(
    cx: &mut TestAppContext,
) {
    let (scratch, view1, cx) = app_on_repo(cx);
    let wt_a = scratch.worktree.clone();
    let core = view1.read_with(cx, |app, _| app.core.clone());
    let file = format!("{wt_a}/notes.txt");

    // Open notes.txt in Window 1, then pop out the OTHER (shell) tab into detached Window 2.
    let (pane_id, shell_tab_id) = view1.update_in(cx, |app, window, cx| {
        let pane_id = app.current_pane(cx).unwrap().id.clone();
        let shell_tab_id = app.current_pane(cx).unwrap().tabs[0].id.clone();
        app.open_file(&file, None, None, window, cx);
        (pane_id, shell_tab_id)
    });
    cx.run_until_parked();
    assert_eq!(core.read_with(cx, |c, _| c.editors.len()), 1);

    assert!(core.update(cx, |core, cx| {
        let wid1 = core.windows[0].id.clone();
        core.move_tab_to_new_window(&wid1, &pane_id, &shell_tab_id, None, cx)
    }));
    let windows = wait_for_window_count(&core, 2, cx);
    let (_, handle1, _) = windows[0].clone();
    let (_, handle2, view2) = windows[1].clone();

    // Opening notes.txt from detached Window 2 must reuse Window 1's editor (never duplicate).
    let _ = cx.update_window(handle2, |_, window, cx| {
        view2.update(cx, |app, cx| app.open_file(&file, None, None, window, cx));
    });
    cx.run_until_parked();
    assert_eq!(core.read_with(cx, |c, _| c.editors.len()), 1);
    assert_eq!(core.read_with(cx, |c, _| c.window_count()), 2);

    // Close primary Window 1 (parking wt_a's primary tree + editor in core.trees).
    let _ = cx.update_window(handle1, |_, window, cx| {
        if view1.update(cx, |app, cx| app.handle_window_should_close(window, cx)) {
            window.remove_window();
        }
    });
    wait_for_window_count(&core, 1, cx);

    // Opening notes.txt from detached Window 2 must reopen the parked primary tree, not duplicate.
    let _ = cx.update_window(handle2, |_, window, cx| {
        view2.update(cx, |app, cx| app.open_file(&file, None, None, window, cx));
    });
    wait_for_window_count(&core, 2, cx);
    assert_eq!(core.read_with(cx, |c, _| c.editors.len()), 1);
}

#[gpui_kit::test]
fn switching_detached_window_with_unhydrated_primary_keeps_detached_terminals(
    cx: &mut TestAppContext,
) {
    let (scratch, view1, cx) = app_on_repo(cx);
    let wt_a = scratch.worktree.clone();
    let wt_b = add_second_worktree(&scratch, "feature-b", &view1, cx);
    let core = view1.read_with(cx, |app, _| app.core.clone());

    // Add a tracked terminal tab in Window 1 and pop it out into detached Window 2.
    let (pane_id, tab_id, term_id) = view1.update_in(cx, |app, window, cx| {
        let pane_id = app.current_pane(cx).unwrap().id.clone();
        let mut tab = PaneTab::new(PaneTabKind::Shell, "Detached Kept");
        let term_id = uuid::Uuid::new_v4().to_string();
        tab.terminal_id = Some(term_id.clone());
        let tab_id = tab.id.clone();
        app.add_tab(&pane_id, tab, window, cx);
        (pane_id, tab_id, term_id)
    });
    assert!(core.update(cx, |core, cx| {
        let wid1 = core.windows[0].id.clone();
        core.move_tab_to_new_window(&wid1, &pane_id, &tab_id, None, cx)
    }));
    let windows = wait_for_window_count(&core, 2, cx);
    let (_, handle1, _) = windows[0].clone();
    let (_, handle2, view2) = windows[1].clone();

    // Close Window 1 and evict wt_a from core.trees to simulate a restored session
    // where only the detached window was open and primary was unhydrated.
    let _ = cx.update_window(handle1, |_, window, cx| {
        if view1.update(cx, |app, cx| app.handle_window_should_close(window, cx)) {
            window.remove_window();
        }
    });
    wait_for_window_count(&core, 1, cx);
    core.update(cx, |c, _| {
        c.trees.remove(&wt_a);
        c.tab_terminals.insert((wt_a.clone(), term_id.clone()));
        c.closed_terminals.clear();
    });

    // Switch detached Window 2 to wt_b: primary wt_a must hydrate BEFORE detached_tree
    // is taken, so `term_id` is never dropped/closed during merge.
    let _ = cx.update_window(handle2, |_, window, cx| {
        view2.update(cx, |app, cx| app.select_worktree(&wt_b, window, cx));
    });
    cx.run_until_parked();

    core.read_with(cx, |c, _| {
        assert!(
            !c.closed_terminals.contains(&term_id),
            "detached terminal must never be closed while merging into unhydrated primary"
        );
        assert!(
            c.trees.get(&wt_a).is_some_and(|tree| {
                tree.all_panes()
                    .iter()
                    .flat_map(|p| p.tabs.iter())
                    .any(|t| t.terminal_id.as_deref() == Some(term_id.as_str()))
            }),
            "merged primary tree must retain the detached terminal tab"
        );
    });
}

#[gpui_kit::test]
fn closing_last_tab_of_only_detached_window_routes_to_quit(cx: &mut TestAppContext) {
    let (_scratch, view1, cx) = app_on_repo(cx);
    let core = view1.read_with(cx, |app, _| app.core.clone());

    let (pane_id, tab_id) = view1.update_in(cx, |app, window, cx| {
        let pane_id = app.current_pane(cx).unwrap().id.clone();
        let tab = PaneTab::new(PaneTabKind::Shell, "Solo");
        let tab_id = tab.id.clone();
        app.add_tab(&pane_id, tab, window, cx);
        (pane_id, tab_id)
    });
    assert!(core.update(cx, |core, cx| {
        let wid1 = core.windows[0].id.clone();
        core.move_tab_to_new_window(&wid1, &pane_id, &tab_id, None, cx)
    }));
    let windows = wait_for_window_count(&core, 2, cx);
    let (_, handle1, _) = windows[0].clone();
    let (_, handle2, view2) = windows[1].clone();

    // Close primary Window 1 so detached Window 2 is the only window left.
    let _ = cx.update_window(handle1, |_, window, cx| {
        if view1.update(cx, |app, cx| app.handle_window_should_close(window, cx)) {
            window.remove_window();
        }
    });
    wait_for_window_count(&core, 1, cx);

    // Closing the sole remaining detached window's last tab must trigger quit.
    let _ = cx.update_window(handle2, |_, window, cx| {
        view2.update(cx, |app, cx| app.run_command("close-tab", window, cx));
    });
    cx.run_until_parked();
    assert!(core.read_with(cx, |c, _| c.quitting));
}

#[gpui_kit::test]
fn two_detached_windows_on_same_worktree_elect_single_run_pane_owner(cx: &mut TestAppContext) {
    let (scratch, view1, cx) = app_on_repo(cx);
    let wt_a = scratch.worktree.clone();
    let wt_b = add_second_worktree(&scratch, "feature-b", &view1, cx);
    let core = view1.read_with(cx, |app, _| app.core.clone());

    let (pane_id, tab_1, tab_2) = view1.update_in(cx, |app, window, cx| {
        let pane_id = app.current_pane(cx).unwrap().id.clone();
        let t1 = PaneTab::new(PaneTabKind::Shell, "Detached 1");
        let t2 = PaneTab::new(PaneTabKind::Shell, "Detached 2");
        let id1 = t1.id.clone();
        let id2 = t2.id.clone();
        app.add_tab(&pane_id, t1, window, cx);
        app.add_tab(&pane_id, t2, window, cx);
        (pane_id, id1, id2)
    });
    let wid1 = core.read_with(cx, |c, _| c.windows[0].id.clone());
    assert!(core.update(cx, |c, cx| c.move_tab_to_new_window(&wid1, &pane_id, &tab_1, None, cx)));
    wait_for_window_count(&core, 2, cx);
    assert!(core.update(cx, |c, cx| c.move_tab_to_new_window(&wid1, &pane_id, &tab_2, None, cx)));
    let windows = wait_for_window_count(&core, 3, cx);
    let (_, _, view2) = windows[1].clone();
    let (_, _, view3) = windows[2].clone();

    // Switch primary Window 1 away to wt_b so neither detached window has a primary owner.
    view1.update_in(cx, |app, window, cx| app.select_worktree(&wt_b, window, cx));
    cx.run_until_parked();

    let owns2 = view2.read_with(cx, |app, cx| app.owns_run_pane(&wt_a, cx));
    let owns3 = view3.read_with(cx, |app, cx| app.owns_run_pane(&wt_a, cx));
    assert_eq!(
        usize::from(owns2) + usize::from(owns3),
        1,
        "exactly one detached window must own the Run pane (got owns2={owns2}, owns3={owns3})"
    );
}

#[gpui_kit::test]
fn offset_side_by_side_monitors_hit_test_and_tear_off_without_overlap(cx: &mut TestAppContext) {
    use super::{GlobalDisplayRect, detached_frame_for_cursor, hit_test_window_frames};
    use tempest_core::session_state::WindowFrameState;

    let (_scratch, view1, cx) = app_on_repo(cx);
    let core = view1.read_with(cx, |app, _| app.core.clone());
    view1.update_in(cx, |app, window, cx| app.run_command("window.new", window, cx));
    let windows = wait_for_window_count(&core, 2, cx);
    let handle_a = windows[0].1;
    let handle_b = windows[1].1;

    let displays = vec![
        GlobalDisplayRect {
            id: None,
            uuid: Some("disp-left".to_owned()),
            x: 0.0,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
        },
        GlobalDisplayRect {
            id: None,
            uuid: Some("disp-right".to_owned()),
            x: 1920.0,
            y: 0.0,
            width: 2560.0,
            height: 1440.0,
        },
    ];
    let frame = WindowFrameState {
        x: 100.0,
        y: 100.0,
        width: 1000.0,
        height: 700.0,
        maximized: false,
        fullscreen: false,
    };
    let candidates = vec![
        (
            1,
            "win-a".to_owned(),
            handle_a,
            Some("/wt/a".to_owned()),
            Some("disp-left".to_owned()),
            frame.clone(),
        ),
        (
            2,
            "win-b".to_owned(),
            handle_b,
            Some("/wt/b".to_owned()),
            Some("disp-right".to_owned()),
            frame,
        ),
    ];

    // Identical display-relative frames on side-by-side monitors must not overlap globally.
    let hit_left = hit_test_window_frames(300.0, 300.0, &candidates, &displays);
    assert_eq!(hit_left.as_ref().map(|(id, _, _)| id.as_str()), Some("win-a"));

    let hit_right = hit_test_window_frames(2200.0, 300.0, &candidates, &displays);
    assert_eq!(hit_right.as_ref().map(|(id, _, _)| id.as_str()), Some("win-b"));

    assert!(hit_test_window_frames(3500.0, 300.0, &candidates, &displays).is_none());

    // Tearing off at global (3500, 300) computes right-monitor-local coordinates (not clamped on left).
    let (_, detached_frame) = detached_frame_for_cursor(3500.0, 300.0, &displays, None);
    assert!(
        (detached_frame.x - (3500.0 - 1920.0 - 180.0)).abs() < 1.0,
        "expected right-display local x ~1400, got {}",
        detached_frame.x
    );
    assert!((detached_frame.y - 276.0).abs() < 1.0);
}

#[gpui_kit::test]
fn edits_made_during_quit_prompt_trigger_revalidation_before_quitting(cx: &mut TestAppContext) {
    let (scratch, view1, cx) = app_on_repo(cx);
    let wt_b = add_second_worktree(&scratch, "feature-b", &view1, cx);
    let core = view1.read_with(cx, |app, _| app.core.clone());

    let file_a = format!("{}/notes.txt", scratch.worktree);
    let file_b = format!("{wt_b}/notes.txt");

    view1.update_in(cx, |app, window, cx| app.open_file(&file_a, None, None, window, cx));
    view1.update_in(cx, |app, window, cx| app.run_command("window.new", window, cx));
    let windows = wait_for_window_count(&core, 2, cx);
    let (_, handle2, view2) = windows[1].clone();
    let _ = cx.update_window(handle2, |_, window, cx| {
        view2.update(cx, |app, cx| app.open_file(&file_b, None, None, window, cx));
    });
    eventually(cx, "both editors are ready", |cx| {
        core.read_with(cx, |c, cx| {
            c.editors.len() == 2 && c.editors.values().all(|e| e.read(cx).is_ready())
        })
    });

    let ed_a = core.read_with(cx, |c, cx| {
        c.editors.values().find(|e| e.read(cx).path().to_string_lossy() == file_a).unwrap().clone()
    });
    let ed_b = core.read_with(cx, |c, cx| {
        c.editors.values().find(|e| e.read(cx).path().to_string_lossy() == file_b).unwrap().clone()
    });

    // Make editor A dirty and start quit from Window 1.
    view1.update_in(cx, |app, window, cx| {
        ed_a.update(cx, |ed, cx| ed.set_text_for_test("dirty a\n", window, cx));
        app.request_quit(window, cx);
    });
    cx.run_until_parked();

    // While Window 1's quit prompt is open, edit editor B in Window 2!
    let _ = cx.update_window(handle2, |_, window, cx| {
        ed_b.update(cx, |ed, cx| ed.set_text_for_test("dirty b during quit\n", window, cx));
    });

    // Approve discarding editor A: revalidation must detect newly-dirty editor B
    // and prompt again rather than quitting immediately.
    cx.simulate_prompt_answer("Discard Changes and Quit");
    cx.run_until_parked();
    assert!(core.read_with(cx, |c, _| c.quitting), "still in quit prompt loop for editor B");

    // Choosing "Save All and Quit" on the second prompt (which names only B)
    // must save ONLY B and leave explicitly-discarded A original on disk!
    cx.simulate_prompt_answer("Save All and Quit");
    eventually(cx, "editor B saved on second quit prompt", |_| {
        std::fs::read_to_string(&file_b).ok().as_deref() == Some("dirty b during quit\n")
    });
    assert_eq!(
        std::fs::read_to_string(&file_a).unwrap(),
        "one\ntwo\n",
        "explicitly discarded editor A must not be written when saving B on the second prompt"
    );
    assert!(!ed_b.read_with(cx, |e, _| e.is_dirty()));
}

#[gpui_kit::test]
fn restored_detached_hosted_terminal_is_closed_in_hc_when_window_closes(cx: &mut TestAppContext) {
    use crate::host_fs::test_support::ScratchHost;
    use tempest_term::hosted::SessionHost;

    let Some(host) = ScratchHost::start("mwrc") else {
        eprintln!("skipped: hc is not installed");
        return;
    };

    let (scratch, view1, cx) = app_on_repo(cx);
    let core = view1.read_with(cx, |app, _| app.core.clone());

    let script_file = scratch._dir.path().canonicalize().unwrap().join("hold_open.sh");
    std::fs::write(&script_file, "#!/bin/sh\nread _line\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script_file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let session_host = SessionHost::from_client(host.client.clone());
    core.update(cx, |c, _| {
        c.host = Some(session_host.clone());
        c.config.claude_path = Some(script_file.to_string_lossy().into_owned());
    });

    // Spawn a hosted terminal, pop it into detached Window 2, and flush session-state.json.
    let (pane_id, tab_id, term_id) = view1.update_in(cx, |app, window, cx| {
        let pane_id = app.current_pane(cx).unwrap().id.clone();
        let mut tab = PaneTab::new(PaneTabKind::Claude, "Restored Hosted");
        let term_id = uuid::Uuid::new_v4().to_string();
        tab.terminal_id = Some(term_id.clone());
        let tab_id = tab.id.clone();
        app.add_tab(&pane_id, tab, window, cx);
        (pane_id, tab_id, term_id)
    });
    cx.update(|window, cx| window.draw(cx).clear(cx));
    eventually(cx, "hosted terminal running in hc", |_| {
        session_host.hosted().ok().is_some_and(|m| m.contains_key(&term_id))
    });

    assert!(core.update(cx, |c, cx| {
        let wid1 = c.windows[0].id.clone();
        c.move_tab_to_new_window(&wid1, &pane_id, &tab_id, None, cx)
    }));
    wait_for_window_count(&core, 2, cx);
    core.update(cx, |c, cx| {
        c.sync_session_windows(cx);
        if let Some(session) = &mut c.session {
            session.flush().unwrap();
        }
    });

    // Fresh AppCore restoring primary Window 1 + detached Window 2 against the SAME hc,
    // exercising the exact live-restart path (`loaded.host` + `loaded.running` populated).
    let paths = Paths::new(&scratch.config);
    let mut loaded = super::load(paths.clone(), false);
    loaded.running = session_host.hosted().ok();
    loaded.host = Some(session_host.clone());
    let fresh_core = cx.update(|_, cx| cx.new(|cx| AppCore::new_unloaded(paths, false, cx)));
    let _fresh_w1 = cx.update(|_, cx| {
        gpui_kit::open_window(Default::default(), cx, |window, cx| {
            cx.new(|cx| AppView::with_core(fresh_core.clone(), WindowInit::initial(), window, cx))
        })
        .unwrap()
    });
    fresh_core.update(cx, |c, cx| c.finish_loading(loaded, cx));
    eventually(cx, "fresh launch restored primary + detached windows", |cx| {
        fresh_core.read_with(cx, |c, _| c.loaded && c.windows.len() == 2)
    });

    // Immediately close the restored detached window without mutating any tree first.
    let (_, det_handle, det_view) = fresh_core.read_with(cx, |c, _| {
        let w = c.windows.iter().find(|w| w.detached).unwrap();
        (w.id.clone(), w.handle, w.view.upgrade().unwrap())
    });
    let _ = cx.update_window(det_handle, |_, window, cx| {
        let allow = det_view.update(cx, |app, cx| app.handle_window_should_close(window, cx));
        if allow {
            window.remove_window();
        }
    });
    cx.run_until_parked();
    // If prompt appeared (because hosted terminal is running), confirm closing it.
    if fresh_core.read_with(cx, |c, _| c.windows.len() > 1) {
        cx.simulate_prompt_answer("Close Window");
    }
    wait_for_window_count(&fresh_core, 1, cx);

    // `drop_closed_terminals` must have seen `term_id` in `tab_terminals` and closed it in hc!
    eventually(cx, "restored detached terminal closed in hc", |_| {
        session_host.hosted().ok().is_some_and(|m| !m.contains_key(&term_id))
    });
}

#[gpui_kit::test]
fn opening_file_from_restored_detached_window_hydrates_persisted_primary(cx: &mut TestAppContext) {
    let (scratch, view1, cx) = app_on_repo(cx);
    let wt_a = scratch.worktree.clone();
    let core = view1.read_with(cx, |app, _| app.core.clone());
    let file = format!("{wt_a}/notes.txt");

    // Open notes.txt in primary Window 1, detach the shell tab, close primary, flush session.
    let (pane_id, shell_tab_id) = view1.update_in(cx, |app, window, cx| {
        let pane_id = app.current_pane(cx).unwrap().id.clone();
        let shell_tab_id = app.current_pane(cx).unwrap().tabs[0].id.clone();
        app.open_file(&file, None, None, window, cx);
        (pane_id, shell_tab_id)
    });
    cx.run_until_parked();
    assert!(core.update(cx, |c, cx| {
        let wid1 = c.windows[0].id.clone();
        c.move_tab_to_new_window(&wid1, &pane_id, &shell_tab_id, None, cx)
    }));
    let windows = wait_for_window_count(&core, 2, cx);
    let (_, handle1, _) = windows[0].clone();
    let _ = cx.update_window(handle1, |_, window, cx| {
        if view1.update(cx, |app, cx| app.handle_window_should_close(window, cx)) {
            window.remove_window();
        }
    });
    wait_for_window_count(&core, 1, cx);
    core.update(cx, |c, cx| {
        c.sync_session_windows(cx);
        if let Some(session) = &mut c.session {
            session.flush().unwrap();
        }
    });

    // Fresh launch restores ONLY the detached window (primary tree for wt_a is persisted, not hydrated).
    let paths = Paths::new(&scratch.config);
    let app_cx: &mut TestAppContext = cx;
    let fresh_core = app_cx.update(|cx| cx.new(|cx| AppCore::new(paths, false, cx)));
    let _fresh_win = app_cx.update(|cx| {
        gpui_kit::open_window(Default::default(), cx, |window, cx| {
            cx.new(|cx| AppView::with_core(fresh_core.clone(), WindowInit::initial(), window, cx))
        })
        .unwrap()
    });
    eventually(cx, "detached-only restore finished", |cx| {
        fresh_core.read_with(cx, |c, _| c.loaded && c.windows.len() == 1 && c.windows[0].detached)
    });
    assert!(
        !fresh_core.read_with(cx, |c, _| c.trees.contains_key(&wt_a)),
        "primary tree starts unhydrated after detached-only restart"
    );

    // Opening notes.txt from the restored detached window must hydrate and open the primary
    // window rather than creating a duplicate editor inside the detached window.
    let (_, det_handle, det_view) = fresh_core.read_with(cx, |c, _| {
        let w = &c.windows[0];
        (w.id.clone(), w.handle, w.view.upgrade().unwrap())
    });
    let _ = cx.update_window(det_handle, |_, window, cx| {
        det_view.update(cx, |app, cx| app.open_file(&file, None, None, window, cx));
    });
    wait_for_window_count(&fresh_core, 2, cx);
    let det_has_file = det_view.read_with(cx, |app, cx| {
        app.current_tree(cx).is_some_and(|(_, t)| {
            t.all_panes()
                .iter()
                .flat_map(|p| p.tabs.iter())
                .any(|tab| tab.editor_file_path.as_deref() == Some(file.as_str()))
        })
    });
    assert!(!det_has_file, "detached window must not duplicate file already in persisted primary");
    assert!(fresh_core.read_with(cx, |c, _| c.primary_window_for(&wt_a).is_some()));
}

#[gpui_kit::test]
fn failed_detached_move_rollback_restores_tab_to_detached_source_window(cx: &mut TestAppContext) {
    use super::core::PendingDetachedMove;
    use tempest_core::pane::{Pane, PaneNode};

    let (scratch, view1, cx) = app_on_repo(cx);
    let wt_a = scratch.worktree.clone();
    let core = view1.read_with(cx, |app, _| app.core.clone());

    let (pane_id, tab_id) = view1.update_in(cx, |app, window, cx| {
        let pane_id = app.current_pane(cx).unwrap().id.clone();
        let tab = PaneTab::new(PaneTabKind::Shell, "Detached A");
        let tab_id = tab.id.clone();
        app.add_tab(&pane_id, tab, window, cx);
        (pane_id, tab_id)
    });
    assert!(core.update(cx, |c, cx| {
        let wid1 = c.windows[0].id.clone();
        c.move_tab_to_new_window(&wid1, &pane_id, &tab_id, None, cx)
    }));
    let windows = wait_for_window_count(&core, 2, cx);
    let (wid2, _, _) = windows[1].clone();
    let det_pane_id = core.read_with(cx, |c, _| {
        c.window_by_id(&wid2).unwrap().detached_tree.as_ref().unwrap().all_panes()[0].id.clone()
    });

    // Evict primary tree so rollback MUST target the detached source window.
    core.update(cx, |c, cx| {
        c.trees.remove(&wt_a);
        let orphan_tab = PaneTab::new(PaneTabKind::Editor, "unsaved.txt");
        let pending = PendingDetachedMove {
            source_window_id: wid2.clone(),
            source_pane_id: det_pane_id.clone(),
            worktree: wt_a.clone(),
            tree: PaneNode::Leaf(Pane::new(Some(orphan_tab))),
        };
        c.rollback_pending_detached_move(pending, cx);
    });
    core.read_with(cx, |c, _| {
        let det_tree = c.window_by_id(&wid2).unwrap().detached_tree.as_ref().unwrap();
        assert!(
            det_tree
                .all_panes()
                .iter()
                .flat_map(|p| p.tabs.iter())
                .any(|t| t.label == "unsaved.txt"),
            "failed tear-off must roll back into detached source window even when primary is unhydrated"
        );
    });
}

#[gpui_kit::test]
fn pending_windows_restore_is_preserved_across_window_sync(cx: &mut TestAppContext) {
    use tempest_core::session_state::WindowSessionState;

    let (scratch, view1, cx) = app_on_repo(cx);
    let core = view1.read_with(cx, |app, _| app.core.clone());

    let saved_spec = WindowSessionState {
        id: "saved-detached".to_owned(),
        worktree_path: Some(scratch.worktree.clone()),
        detached: true,
        pane_tree: None,
        frame: None,
        display_uuid: None,
        sidebar_visible: Some(false),
        sidebar_width: None,
        session_panel_visible: None,
        session_panel_width: None,
        extra: Default::default(),
    };
    core.update(cx, |c, cx| {
        if let Some(session) = &mut c.session {
            session.save_windows(vec![saved_spec.clone()]);
        }
        c.pending_windows_restore = Some(vec![saved_spec.clone()]);
        // Frame/resize sync while cutover prompt is still open must NOT clobber saved windows.
        c.sync_session_windows(cx);
    });

    core.read_with(cx, |c, _| {
        assert!(c.snapshot_windows_for_persistence().is_none());
        let persisted = c.session.as_ref().unwrap().windows();
        assert_eq!(persisted.len(), 1);
        assert_eq!(persisted[0].id, "saved-detached");
    });
}

#[gpui_kit::test]
fn closing_moved_tab_after_async_save_does_not_close_other_tab_in_detached_window(
    cx: &mut TestAppContext,
) {
    let (scratch, view1, cx) = app_on_repo(cx);
    let core = view1.read_with(cx, |app, _| app.core.clone());
    let file = format!("{}/notes.txt", scratch.worktree);

    // Add an extra shell tab FIRST, then open notes.txt so the editor tab is selected and ready.
    let (pane_id, editor_tab_id, shell_tab_id) = view1.update_in(cx, |app, window, cx| {
        let pane_id = app.current_pane(cx).unwrap().id.clone();
        let shell = PaneTab::new(PaneTabKind::Shell, "Keep Me");
        let shell_tab_id = shell.id.clone();
        app.add_tab(&pane_id, shell, window, cx);
        app.open_file(&file, None, None, window, cx);
        let editor_tab_id = app.current_pane(cx).unwrap().selected_tab_id.clone().unwrap();
        (pane_id, editor_tab_id, shell_tab_id)
    });
    eventually(cx, "editor ready", |cx| {
        core.read_with(cx, |c, cx| {
            c.editors.get(&editor_tab_id).is_some_and(|e| e.read(cx).is_ready())
        })
    });
    let editor = core.read_with(cx, |c, _| c.editors.get(&editor_tab_id).unwrap().clone());
    view1.update_in(cx, |_app, window, cx| {
        editor.update(cx, |ed, cx| ed.set_text_for_test("edited\n", window, cx));
    });

    let wid1 = core.read_with(cx, |c, _| c.windows[0].id.clone());
    assert!(core.update(cx, |c, cx| {
        c.move_tab_to_new_window(&wid1, &pane_id, &editor_tab_id, None, cx)
    }));
    let windows = wait_for_window_count(&core, 2, cx);
    let (wid2, handle2, view2) = windows[1].clone();
    assert!(core.update(cx, |c, cx| {
        c.move_tab_between_windows(&wid1, &pane_id, &shell_tab_id, &wid2, None, None, None, cx)
    }));
    cx.run_until_parked();

    // Start closing the dirty editor tab inside detached Window 2 -> opens confirmation prompt.
    let det_pane_id = core.read_with(cx, |c, _| {
        c.window_by_id(&wid2).unwrap().detached_tree.as_ref().unwrap().all_panes()[0].id.clone()
    });
    let _ = cx.update_window(handle2, |_, window, cx| {
        view2.update(cx, |app, cx| app.close_tab(&det_pane_id, &editor_tab_id, window, cx));
    });
    cx.run_until_parked();

    // While the prompt is open, move the dirty editor back to Window 1 so Window 2 has ONLY "Keep Me".
    assert!(core.update(cx, |c, cx| {
        c.move_tab_between_windows(&wid2, &det_pane_id, &editor_tab_id, &wid1, None, None, None, cx)
    }));
    cx.run_until_parked();

    // Confirming "Don't Save" on the stale prompt must NOT close Window 2 or "Keep Me".
    cx.simulate_prompt_answer("Don't Save");
    cx.run_until_parked();
    assert_eq!(core.read_with(cx, |c, _| c.window_count()), 2);
    core.read_with(cx, |c, _| {
        let det_tree = c.window_by_id(&wid2).unwrap().detached_tree.as_ref().unwrap();
        assert!(
            det_tree.find_pane_by_tab_id(&shell_tab_id).is_some(),
            "other tab in detached window must remain untouched"
        );
    });
}

#[gpui_kit::test]
fn architecture_pops_its_dependency_graph_out_into_a_window_of_its_own(cx: &mut TestAppContext) {
    let (scratch, view1, cx) = app_on_repo(cx);
    let wt_a = scratch.worktree.clone();
    let wt_b = add_second_worktree(&scratch, "feature-b", &view1, cx);
    let core = view1.read_with(cx, |app, _| app.core.clone());

    // The first of two tabs is in front, beside an empty pane with the focus.
    let before = view1.update_in(cx, |app, window, cx| {
        let pane = app.current_pane(cx).unwrap().clone();
        app.add_tab(&pane.id, PaneTab::new(PaneTabKind::Browser, "Other"), window, cx);
        app.select_tab(&pane.id, &pane.tabs[0].id, window, cx);
        app.open_architecture_for_selected(window, cx);
        app.core.update(cx, |core, _| {
            let empty = Pane::new(None);
            let tree = PaneNode::split(
                vec![core.trees[&wt_a].clone(), PaneNode::Leaf(empty.clone())],
                None,
            );
            core.trees.insert(wt_a.clone(), tree);
            app.focused_panes.insert(wt_a.clone(), empty.id);
            format!("{:?}", core.trees[&wt_a])
        })
    });
    // Choosing another worktree before the page is written changes nothing.
    view1.update_in(cx, |app, _, cx| {
        let view = app.architecture.clone().unwrap();
        view.update(cx, |_, cx| {
            cx.emit(crate::architecture_view::ArchitectureViewEvent::PopOutDiagram {
                title: "repo dependency graph".into(),
                mermaid: "flowchart LR\n  core --> ui".into(),
            })
        });
    });
    view1.update_in(cx, |app, window, cx| app.select_worktree(&wt_b, window, cx));
    let windows = wait_for_window_count(&core, 2, cx);
    let (_, handle2, _) = windows[1].clone();
    let _ = cx.update_window(handle2, |_, window, cx| window.draw(cx).clear(cx));

    core.read_with(cx, |c, _| {
        assert_eq!(c.windows[1].worktree.as_deref(), Some(wt_a.as_str()));
        let tree = c.windows[1].detached_tree.as_ref().expect("a detached window");
        let tabs: Vec<_> = tree.all_panes().into_iter().flat_map(|p| p.tabs.clone()).collect();
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs[0].kind, PaneTabKind::Browser);
        let url = tabs[0].browser_url.as_deref().expect("the page's address");
        let path = url.strip_prefix("file://").expect("a page on disk");
        let html = std::fs::read_to_string(path).unwrap();
        assert!(html.contains("flowchart LR") && html.contains("id=\"zoom-in\""));
        // The window it came from keeps its selected tab and its empty split.
        assert_eq!(format!("{:?}", c.trees[&wt_a]), before);
    });
}
