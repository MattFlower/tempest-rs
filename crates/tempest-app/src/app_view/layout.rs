//! The sizes of the panels, kept between runs. tempest2 keeps these in
//! its web view's local storage; here they have a small file of their
//! own beside the settings.

use std::collections::HashSet;

use gpui_kit::{App, Context};
use tempest_core::config::Paths;
pub(super) use tempest_core::layout::{EditorViewState, Layout, RunPaneLayout};

use super::AppView;

/// Cap persisted editor view states so `layout.json` stays lean over time.
const MAX_EDITOR_VIEW_STATES: usize = 500;

impl AppView {
    /// The layout as it stands.
    pub(super) fn layout(&self) -> Layout {
        Layout {
            sidebar_width: Some(self.sidebar_width),
            session_panel_width: Some(self.session_panel_width),
            session_panel_visible: self.session_panel_visible,
            run_panes: self.run_pane_layouts(),
            open_directories: self.open_directories(),
            git_list_width: self.git_list_width,
            jj_list_width: self.jj_list_width,
            ai_panel_ratio: self.ai_panel_ratio,
            core_install_declined: self.core_install_declined,
            skipped_update: self.updates.skipped.clone(),
            editor_view_states: self.editor_view_states.clone(),
        }
    }

    /// Take up a layout read from disk, within what the panels allow.
    pub(super) fn apply_layout(&mut self, layout: Layout) {
        if let Some(width) = layout.sidebar_width.filter(|width| width.is_finite()) {
            self.sidebar_width = width.clamp(180., 520.);
        }
        if let Some(width) = layout.session_panel_width.filter(|width| width.is_finite()) {
            self.session_panel_width = width.clamp(220., 640.);
        }
        self.session_panel_visible = layout.session_panel_visible;
        self.restore_run_panes(&layout.run_panes);
        self.remembered_directories = layout.open_directories;
        self.git_list_width = layout.git_list_width.filter(|width| width.is_finite());
        self.jj_list_width = layout.jj_list_width.filter(|width| width.is_finite());
        self.ai_panel_ratio = layout.ai_panel_ratio.filter(|ratio| ratio.is_finite());
        self.core_install_declined = layout.core_install_declined;
        self.updates.skipped = layout.skipped_update;
        self.editor_view_states = layout
            .editor_view_states
            .into_iter()
            .map(|(path, state)| (path, state.sanitized()))
            .collect();
        self.saved_layout = self.layout();
    }

    /// Snapshot cursor, selection and scroll state from every open built-in
    /// editor into `self.editor_view_states`.
    pub(super) fn snapshot_editor_view_states(&mut self, cx: &App) {
        let mut open_paths = HashSet::new();
        for editor in self.editors.values() {
            let editor = editor.read(cx);
            let path = editor.path().to_string_lossy().into_owned();
            if let Some(state) = editor.view_state(cx) {
                self.editor_view_states.insert(path.clone(), state);
            }
            open_paths.insert(path);
        }
        if self.editor_view_states.len() > MAX_EDITOR_VIEW_STATES {
            let excess = self.editor_view_states.len() - MAX_EDITOR_VIEW_STATES;
            let drop_keys: Vec<String> = self
                .editor_view_states
                .keys()
                .filter(|path| !open_paths.contains(*path))
                .take(excess)
                .cloned()
                .collect();
            for key in drop_keys {
                self.editor_view_states.remove(&key);
            }
        }
    }

    /// Snapshot the final layout on quit if anything changed since the last
    /// write (such as an editor cursor or scroll change inside the debounce window).
    pub(super) fn layout_for_quit(&mut self, cx: &App) -> Option<(Layout, Paths)> {
        self.snapshot_editor_view_states(cx);
        if !self.live {
            return None;
        }
        let layout = self.layout();
        if layout == self.saved_layout {
            return None;
        }
        self.saved_layout = layout.clone();
        Some((layout, self.paths.clone()))
    }

    /// Write the layout, soon, if it has changed since it was last
    /// written. Changes close together share one write, and there is only
    /// ever one write under way. Cheap to call often: it is called
    /// whenever a drag ends, a panel is shown or hidden, or an editor's
    /// cursor or scroll moves.
    pub(super) fn save_layout(&mut self, cx: &mut Context<Self>) {
        self.snapshot_editor_view_states(cx);
        if !self.live || self.layout_save_scheduled || self.layout() == self.saved_layout {
            return;
        }
        self.layout_save_scheduled = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(std::time::Duration::from_millis(300)).await;
            let Ok((layout, paths)) = this.update(cx, |this, cx| {
                this.snapshot_editor_view_states(cx);
                let layout = this.layout();
                this.saved_layout = layout.clone();
                (layout, this.paths.clone())
            }) else {
                return;
            };
            let _ = cx.background_executor().spawn(async move { layout.save(&paths) }).await;
            let _ = this.update(cx, |this, cx| {
                this.layout_save_scheduled = false;
                // Something may have changed while that was being written.
                this.save_layout(cx);
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{Entity, MouseButton, TestAppContext, VisualTestContext};
    use tempest_core::config::Paths;
    use tempest_core::layout::EditorViewState;

    use crate::app_view::AppView;
    use crate::app_view::test_support::{app_on_repo, eventually};
    use crate::editor_view::EditorView;

    fn front_editor(
        view: &Entity<AppView>,
        cx: &mut VisualTestContext,
    ) -> Option<Entity<EditorView>> {
        view.read_with(cx, |app, _| {
            let tab = app.current_pane()?.selected_tab()?;
            app.editors.get(&tab.id).cloned()
        })
    }

    fn draw(cx: &mut VisualTestContext) {
        cx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        });
        cx.run_until_parked();
    }

    fn open_and_wait(
        view: &Entity<AppView>,
        path: &str,
        line: Option<u32>,
        cx: &mut VisualTestContext,
    ) -> Entity<EditorView> {
        view.update_in(cx, |app, window, cx| app.open_file(path, line, None, window, cx));
        eventually(cx, "editor tab loaded", |cx| {
            front_editor(view, cx)
                .is_some_and(|editor| editor.read_with(cx, |editor, _| editor.is_ready()))
        });
        draw(cx);
        front_editor(view, cx).unwrap()
    }

    #[gpui_kit::test]
    fn editor_view_state_survives_tab_switch_reopen_and_restart(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let tall_path = format!("{}/tall.ts", scratch.worktree);
        let other_path = format!("{}/other.ts", scratch.worktree);
        let tall_contents: String =
            (0..200).map(|i| format!("export const item_{i:03} = {i};\n")).collect();
        std::fs::write(&tall_path, &tall_contents).unwrap();
        std::fs::write(&other_path, "export const other = true;\n").unwrap();

        let editor = open_and_wait(&view, &tall_path, None, cx);
        let target_state = EditorViewState {
            cursor_line: 110,
            cursor_column: 15,
            anchor_line: Some(110),
            anchor_column: Some(10),
            scroll_left: 0.0,
            scroll_top: 850.0,
        };
        editor.update(cx, |editor, cx| editor.apply_test_view_state(&target_state, cx));
        draw(cx);

        let before_switch = editor.read_with(cx, |editor, cx| editor.view_state(cx)).unwrap();
        assert_eq!(before_switch.cursor_line, 110);
        assert_eq!(before_switch.cursor_column, 15);
        assert_eq!(before_switch.anchor(), Some((110, 10)));
        assert!((before_switch.scroll_top - 850.0).abs() < 2.0);

        // 1. Switch to another tab and back: cursor, selection and scroll stay intact.
        let _other = open_and_wait(&view, &other_path, None, cx);
        let tall_tab = view.read_with(cx, |app, _| {
            let pane = app.current_pane().unwrap();
            let tab = pane
                .tabs
                .iter()
                .find(|tab| tab.editor_file_path.as_deref() == Some(tall_path.as_str()))
                .unwrap();
            (pane.id.clone(), tab.id.clone())
        });
        view.update_in(cx, |app, window, cx| app.select_tab(&tall_tab.0, &tall_tab.1, window, cx));
        draw(cx);
        let after_switch = front_editor(&view, cx)
            .unwrap()
            .read_with(cx, |editor, cx| editor.view_state(cx))
            .unwrap();
        assert_eq!(after_switch.cursor_line, 110);
        assert_eq!(after_switch.cursor_column, 15);
        assert_eq!(after_switch.anchor(), Some((110, 10)));
        assert!((after_switch.scroll_top - 850.0).abs() < 2.0);

        // 2. Close the tab and reopen the same file: view state is restored.
        view.update_in(cx, |app, window, cx| app.close_tab(&tall_tab.0, &tall_tab.1, window, cx));
        draw(cx);
        let reopened = open_and_wait(&view, &tall_path, None, cx);
        let after_reopen = reopened.read_with(cx, |editor, cx| editor.view_state(cx)).unwrap();
        assert_eq!(after_reopen.cursor_line, 110);
        assert_eq!(after_reopen.cursor_column, 15);
        assert_eq!(after_reopen.anchor(), Some((110, 10)));
        assert!((after_reopen.scroll_top - 850.0).abs() < 2.0);
    }

    #[gpui_kit::test]
    fn editor_view_state_restores_across_app_runs_and_respects_explicit_line(
        cx: &mut TestAppContext,
    ) {
        let (scratch, tall_path, paths) = {
            let (scratch, view, vcx) = app_on_repo(cx);
            let tall_path = format!("{}/run.ts", scratch.worktree);
            let tall_contents: String =
                (0..200).map(|i| format!("export const row_{i:03} = {i};\n")).collect();
            std::fs::write(&tall_path, &tall_contents).unwrap();

            // Open with an explicit jump to line 10, then move to line 140 and scroll down.
            let editor = open_and_wait(&view, &tall_path, Some(10), vcx);
            assert_eq!(editor.read_with(vcx, |editor, cx| editor.cursor_line(cx)), Some(9));

            let moved = EditorViewState {
                cursor_line: 140,
                cursor_column: 12,
                anchor_line: None,
                anchor_column: None,
                scroll_left: 0.0,
                scroll_top: 1100.0,
            };
            editor.update(vcx, |editor, cx| editor.apply_test_view_state(&moved, cx));
            draw(vcx);

            // Write both layout.json and session-state.json to disk.
            let paths = Paths::new(&scratch.config);
            view.update(vcx, |app, cx| {
                app.snapshot_editor_view_states(cx);
                app.layout().save(&paths).unwrap();
                if let Some(session) = app.session.as_mut()
                    && let Some((file, bytes)) = session.take_pending_write()
                {
                    std::fs::write(file, bytes).unwrap();
                }
            });
            (scratch, tall_path, paths)
        };

        // Start a brand-new AppView in a fresh window against the same config directory.
        let (restarted, rcx) =
            cx.add_window_view(|window, cx| AppView::with_paths(paths, false, window, cx));
        eventually(rcx, "restarted app restored editor tab", |cx| {
            front_editor(&restarted, cx)
                .is_some_and(|editor| editor.read_with(cx, |editor, _| editor.is_ready()))
        });
        draw(rcx);

        let restored_state = front_editor(&restarted, rcx)
            .unwrap()
            .read_with(rcx, |editor, cx| editor.view_state(cx))
            .unwrap();
        // Must restore line 140 & scroll ~1100, NOT the stale initial editorLineNumber 10!
        assert_eq!(restored_state.cursor_line, 140);
        assert_eq!(restored_state.cursor_column, 12);
        assert!(
            (restored_state.scroll_top - 1100.0).abs() < 2.0,
            "expected scroll_top ~1100 after restart, got {}",
            restored_state.scroll_top
        );

        // Closing and explicitly opening at line 5 overrides the saved view state.
        let tab_info = restarted.read_with(rcx, |app, _| {
            let pane = app.current_pane().unwrap();
            (pane.id.clone(), pane.selected_tab().unwrap().id.clone())
        });
        restarted
            .update_in(rcx, |app, window, cx| app.close_tab(&tab_info.0, &tab_info.1, window, cx));
        draw(rcx);
        let jumped = open_and_wait(&restarted, &tall_path, Some(5), rcx);
        assert_eq!(jumped.read_with(rcx, |editor, cx| editor.cursor_line(cx)), Some(4));
        drop(scratch);
    }

    #[gpui_kit::test]
    fn cmd_click_import_link_opens_target_tab_preserving_view_state(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let helper_path = format!("{}/helper.ts", scratch.worktree);
        let main_path = format!("{}/main.ts", scratch.worktree);
        let helper_contents: String =
            (0..150).map(|i| format!("export const val_{i:03} = {i};\n")).collect();
        std::fs::write(&helper_path, &helper_contents).unwrap();
        let main_contents = "import { val_001 } from \"./helper\";\nconsole.log(val_001);\n";
        std::fs::write(&main_path, main_contents).unwrap();

        let main_editor = open_and_wait(&view, &main_path, None, cx);
        let spec_offset = main_contents.find("./helper").unwrap() + 3;
        let click_at = main_editor
            .read_with(cx, |editor, cx| editor.point_for_offset(spec_offset, cx))
            .unwrap();

        // Cmd+click opens helper.ts in a new editor tab.
        cx.simulate_mouse_down(
            click_at,
            MouseButton::Left,
            gpui_kit::Modifiers { platform: true, ..Default::default() },
        );
        eventually(cx, "helper.ts opened in front tab", |cx| {
            front_editor(&view, cx).is_some_and(|editor| {
                editor.read_with(cx, |editor, _| {
                    editor.is_ready() && editor.path().to_string_lossy() == helper_path
                })
            })
        });
        draw(cx);

        // Move cursor and scroll down in helper.ts, then switch back to main.ts.
        let helper_editor = front_editor(&view, cx).unwrap();
        let helper_pos = EditorViewState {
            cursor_line: 80,
            cursor_column: 5,
            anchor_line: None,
            anchor_column: None,
            scroll_left: 0.0,
            scroll_top: 600.0,
        };
        helper_editor.update(cx, |editor, cx| editor.apply_test_view_state(&helper_pos, cx));
        draw(cx);

        let main_tab = view.read_with(cx, |app, _| {
            let pane = app.current_pane().unwrap();
            let tab = pane
                .tabs
                .iter()
                .find(|tab| tab.editor_file_path.as_deref() == Some(main_path.as_str()))
                .unwrap();
            (pane.id.clone(), tab.id.clone())
        });
        view.update_in(cx, |app, window, cx| app.select_tab(&main_tab.0, &main_tab.1, window, cx));
        draw(cx);

        // Cmd+click the import link again: focuses helper.ts WITHOUT resetting its cursor/scroll!
        let click_at = main_editor
            .read_with(cx, |editor, cx| editor.point_for_offset(spec_offset, cx))
            .unwrap();
        cx.simulate_mouse_down(
            click_at,
            MouseButton::Left,
            gpui_kit::Modifiers { platform: true, ..Default::default() },
        );
        eventually(cx, "helper.ts brought forward again", |cx| {
            front_editor(&view, cx).is_some_and(|editor| {
                editor.read_with(cx, |editor, _| editor.path().to_string_lossy() == helper_path)
            })
        });
        draw(cx);

        let still = front_editor(&view, cx)
            .unwrap()
            .read_with(cx, |editor, cx| editor.view_state(cx))
            .unwrap();
        assert_eq!(still.cursor_line, 80);
        assert_eq!(still.cursor_column, 5);
        assert!((still.scroll_top - 600.0).abs() < 2.0);
    }
}
