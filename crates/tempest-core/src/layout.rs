//! The sizes of the app's panels, kept between runs in `layout.json`
//! beside the settings. tempest2 keeps these in its web view's local
//! storage; this file is Tempest 3's own.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::{Paths, write_atomic};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Layout {
    pub sidebar_width: Option<f32>,
    pub session_panel_width: Option<f32>,
    pub session_panel_visible: bool,
    /// By worktree path.
    pub run_panes: BTreeMap<String, RunPaneLayout>,
    /// The directories open in each worktree's file tree, by worktree
    /// path: full paths, sorted.
    pub open_directories: BTreeMap<String, Vec<String>>,
    /// How wide the lists of the Git view and of the jj view are.
    pub git_list_width: Option<f32>,
    pub jj_list_width: Option<f32>,
    /// The share of the height the AI Context panel takes under a diff.
    pub ai_panel_ratio: Option<f32>,
    /// The offer to install herdr-core was turned down: it is not made
    /// again at launch.
    pub core_install_declined: bool,
    /// The release the user chose to skip: it is not offered again,
    /// though a later one is.
    pub skipped_update: Option<String>,
    /// Last cursor, selection and scroll position of built-in editor files,
    /// keyed by file path.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub editor_view_states: BTreeMap<String, EditorViewState>,
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

fn is_zero_f64(v: &f64) -> bool {
    *v == 0.0
}

/// Persistent view state of an editor: cursor, optional selection anchor
/// and scroll offsets, kept across tab reopens and app restarts.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct EditorViewState {
    /// 0-based line of the caret.
    #[serde(skip_serializing_if = "is_zero_u32")]
    pub cursor_line: u32,
    /// 0-based character column of the caret.
    #[serde(skip_serializing_if = "is_zero_u32")]
    pub cursor_column: u32,
    /// 0-based selection anchor line, present only when text is selected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anchor_line: Option<u32>,
    /// 0-based selection anchor character column, present only when text is selected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anchor_column: Option<u32>,
    /// Horizontal scroll position in pixels (`>= 0.0`).
    #[serde(skip_serializing_if = "is_zero_f64")]
    pub scroll_left: f64,
    /// Vertical scroll position in pixels (`>= 0.0`).
    #[serde(skip_serializing_if = "is_zero_f64")]
    pub scroll_top: f64,
}

impl EditorViewState {
    /// Clamp non-finite or negative scroll offsets to zero and drop collapsed
    /// or half-specified selection anchors.
    pub fn sanitized(mut self) -> Self {
        let clean = |v: f64| if v.is_finite() && v > 0.0 { v } else { 0.0 };
        self.scroll_left = clean(self.scroll_left);
        self.scroll_top = clean(self.scroll_top);
        match (self.anchor_line, self.anchor_column) {
            (Some(line), Some(col)) if (line, col) != (self.cursor_line, self.cursor_column) => {}
            _ => {
                self.anchor_line = None;
                self.anchor_column = None;
            }
        }
        self
    }

    /// Selection anchor `(line, column)` if a non-empty selection is saved.
    pub fn anchor(&self) -> Option<(u32, u32)> {
        let (line, col) = (self.anchor_line?, self.anchor_column?);
        ((line, col) != (self.cursor_line, self.cursor_column)).then_some((line, col))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RunPaneLayout {
    pub visible: bool,
    pub height: Option<f32>,
}

fn file(paths: &Paths) -> PathBuf {
    paths.root().join("layout.json")
}

impl Layout {
    /// Where `layout.json` lives for `paths`.
    pub fn path(paths: &Paths) -> PathBuf {
        file(paths)
    }

    /// Read the file. Missing or unreadable, everything is as it comes.
    pub fn load(paths: &Paths) -> Layout {
        Self::load_from(&file(paths))
    }

    pub fn load_from(file: &Path) -> Layout {
        std::fs::read(file)
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default()
    }

    /// Write the file. Blocks: keep it off the main thread.
    pub fn save(&self, paths: &Paths) -> std::io::Result<()> {
        let text = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        write_atomic(&file(paths), text.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_layout_is_read_back_and_a_bad_file_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("layout.json");
        assert_eq!(Layout::load_from(&file), Layout::default());
        let layout = Layout {
            sidebar_width: Some(300.),
            session_panel_width: None,
            session_panel_visible: true,
            run_panes: BTreeMap::from([(
                "/w".to_owned(),
                RunPaneLayout { visible: true, height: Some(320.) },
            )]),
            open_directories: BTreeMap::from([(
                "/ws/app".to_owned(),
                vec!["/ws/app/src".to_owned()],
            )]),
            git_list_width: Some(340.),
            jj_list_width: None,
            ai_panel_ratio: Some(0.25),
            core_install_declined: true,
            skipped_update: Some("0.28.0".to_owned()),
            editor_view_states: BTreeMap::from([(
                "/ws/app/src/main.ts".to_owned(),
                EditorViewState {
                    cursor_line: 42,
                    cursor_column: 8,
                    anchor_line: Some(40),
                    anchor_column: Some(2),
                    scroll_left: 12.5,
                    scroll_top: 640.0,
                },
            )]),
        };
        std::fs::write(&file, serde_json::to_string(&layout).unwrap()).unwrap();
        assert_eq!(Layout::load_from(&file), layout);
        // A file from a build that knew less, or more.
        std::fs::write(&file, r#"{"sidebarWidth":222,"somethingNew":true}"#).unwrap();
        assert_eq!(Layout::load_from(&file).sidebar_width, Some(222.));
        assert!(Layout::load_from(&file).editor_view_states.is_empty());
        std::fs::write(&file, "nonsense").unwrap();
        assert_eq!(Layout::load_from(&file), Layout::default());
    }

    #[test]
    fn editor_view_state_sanitizes_bad_scroll_and_collapsed_anchor() {
        let dirty = EditorViewState {
            cursor_line: 10,
            cursor_column: 4,
            anchor_line: Some(10),
            anchor_column: Some(4),
            scroll_left: -5.0,
            scroll_top: f64::NAN,
        }
        .sanitized();
        assert_eq!(dirty.anchor(), None);
        assert_eq!(dirty.scroll_left, 0.0);
        assert_eq!(dirty.scroll_top, 0.0);

        let partial_anchor = EditorViewState {
            cursor_line: 10,
            cursor_column: 4,
            anchor_line: Some(2),
            anchor_column: None,
            scroll_left: f64::INFINITY,
            scroll_top: 120.5,
        }
        .sanitized();
        assert_eq!(partial_anchor.anchor(), None);
        assert_eq!(partial_anchor.scroll_left, 0.0);
        assert_eq!(partial_anchor.scroll_top, 120.5);
    }
}
