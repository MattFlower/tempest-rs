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
    /// By workspace path.
    pub run_panes: BTreeMap<String, RunPaneLayout>,
    /// The directories open in each workspace's file tree, by workspace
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
        };
        std::fs::write(&file, serde_json::to_string(&layout).unwrap()).unwrap();
        assert_eq!(Layout::load_from(&file), layout);
        // A file from a build that knew less, or more.
        std::fs::write(&file, r#"{"sidebarWidth":222,"somethingNew":true}"#).unwrap();
        assert_eq!(Layout::load_from(&file).sidebar_width, Some(222.));
        std::fs::write(&file, "nonsense").unwrap();
        assert_eq!(Layout::load_from(&file), Layout::default());
    }
}
