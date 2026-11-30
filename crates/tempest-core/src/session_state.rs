//! `session-state.json`: what was open when Tempest last ran. Pane layouts
//! per workspace, the selected workspace, sidebar and file-tree state, and
//! recently opened files.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use crate::config::{Paths, write_atomic};
use crate::pane::PaneNodeState;

const CURRENT_VERSION: u32 = 1;
const RECENT_FILES_LIMIT: usize = 50;

fn now_iso() -> String {
    humantime::format_rfc3339_millis(SystemTime::now()).to_string()
}

/// The pull request opened from a workspace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenPrState {
    /// jj only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bookmark_name: Option<String>,
    #[serde(rename = "prURL")]
    pub pr_url: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspacePaneState {
    pub workspace_path: String,
    pub pane_tree: PaneNodeState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_state: Option<OpenPrState>,
    /// Where older builds kept recent files; moved to the top level on load.
    #[serde(default, skip_serializing)]
    recent_files: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SidebarView {
    Workspaces,
    Files,
    Attention,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileTreeSessionState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_sidebar_view: Option<SidebarView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expanded_repo_ids: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expanded_workspace_paths: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expanded_dirs: Option<Vec<String>>,
    /// The focused row: `repo:<id>`, or `<kind>:<path>`, or a bare path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scroll_top: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_hidden: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_reveal: Option<bool>,
}

/// Read workspaces one by one, so one unreadable layout does not lose the rest.
fn lenient_workspaces<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, WorkspacePaneState>, D::Error> {
    let raw = Map::<String, Value>::deserialize(deserializer)?;
    Ok(raw
        .into_iter()
        .filter_map(|(path, value)| Some((path, serde_json::from_value(value).ok()?)))
        .collect())
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionState {
    pub version: u32,
    #[serde(default)]
    pub saved_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_workspace_path: Option<String>,
    #[serde(default, deserialize_with = "lenient_workspaces")]
    pub workspaces: BTreeMap<String, WorkspacePaneState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collapsed_repo_ids: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_workspace_paths: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_tree: Option<FileTreeSessionState>,
    /// Most recently opened files per workspace, newest first. Kept outside
    /// `workspaces` so saving a pane layout cannot overwrite it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recent_files_by_workspace: Option<BTreeMap<String, Vec<String>>>,
    /// Keys this version does not interpret, written back as read.
    #[serde(flatten)]
    pub unknown: Map<String, Value>,
}

impl SessionState {
    fn empty() -> Self {
        Self {
            version: CURRENT_VERSION,
            saved_at: now_iso(),
            selected_workspace_path: None,
            workspaces: BTreeMap::new(),
            collapsed_repo_ids: None,
            hidden_workspace_paths: None,
            file_tree: None,
            recent_files_by_workspace: None,
            unknown: Map::new(),
        }
    }

    /// A copy limited to workspaces that still exist in the app, for
    /// restoring the UI. The saved state itself is left as it is.
    pub fn filtered_for_known_workspaces<'a>(
        &self,
        known_workspace_paths: impl IntoIterator<Item = &'a str>,
    ) -> SessionState {
        let known: HashSet<&str> = known_workspace_paths.into_iter().collect();
        let is_known_path = |path: &str| {
            known.iter().any(|workspace| {
                path == *workspace
                    || path
                        .strip_prefix(workspace)
                        .is_some_and(|rest| rest.starts_with('/'))
            })
        };
        let is_known_cursor = |cursor: &str| {
            if cursor.is_empty() || cursor.starts_with("repo:") {
                return true;
            }
            let path = ["workspace:", "dir:", "file:", "err:", "loading:", "empty:"]
                .iter()
                .find_map(|prefix| cursor.strip_prefix(prefix))
                .filter(|path| !path.is_empty())
                .unwrap_or(cursor);
            is_known_path(path)
        };

        let mut filtered = self.clone();
        filtered
            .workspaces
            .retain(|path, _| known.contains(path.as_str()));
        filtered.selected_workspace_path = filtered
            .selected_workspace_path
            .filter(|path| known.contains(path.as_str()));
        if let Some(hidden) = &mut filtered.hidden_workspace_paths {
            hidden.retain(|path| known.contains(path.as_str()));
        }
        if let Some(file_tree) = &mut filtered.file_tree {
            if let Some(expanded) = &mut file_tree.expanded_workspace_paths {
                expanded.retain(|path| known.contains(path.as_str()));
            }
            if let Some(expanded) = &mut file_tree.expanded_dirs {
                expanded.retain(|path| is_known_path(path));
            }
            file_tree.cursor = file_tree
                .cursor
                .take()
                .filter(|cursor| is_known_cursor(cursor));
        }
        filtered
    }
}

/// Scrollback that older builds stored inside the pane tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineScrollback {
    pub scrollback: String,
    pub cwd: Option<String>,
}

/// Owns the session state in memory and writes it out when asked.
#[derive(Debug)]
pub struct SessionStateStore {
    file: PathBuf,
    state: Option<SessionState>,
    dirty: bool,
}

impl SessionStateStore {
    pub fn new(paths: &Paths) -> Self {
        Self::at(paths.session_state_file())
    }

    pub fn at(file: impl Into<PathBuf>) -> Self {
        Self {
            file: file.into(),
            state: None,
            dirty: false,
        }
    }

    /// The file this store reads and writes.
    pub fn file(&self) -> &Path {
        &self.file
    }

    pub fn state(&self) -> Option<&SessionState> {
        self.state.as_ref()
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Read the file, once. Workspaces whose directories are gone are
    /// dropped. A file from a newer version is ignored; a corrupt one is
    /// renamed aside.
    pub fn load(&mut self) -> Option<&SessionState> {
        if self.state.is_some() {
            return self.state.as_ref();
        }
        let bytes = std::fs::read(&self.file).ok()?;
        let mut state: SessionState = match serde_json::from_slice(&bytes) {
            Ok(state) => state,
            Err(_) => {
                self.rename_corrupt_file();
                return None;
            }
        };
        if state.version > CURRENT_VERSION {
            return None;
        }

        let mut cleaned = false;
        let exists = |path: &str| Path::new(path).exists();

        let before = state.workspaces.len();
        state.workspaces.retain(|path, _| exists(path));
        cleaned |= state.workspaces.len() != before;

        let mut recent = state.recent_files_by_workspace.take().unwrap_or_default();
        for (path, workspace) in &mut state.workspaces {
            if let Some(legacy) = workspace
                .recent_files
                .take()
                .filter(|files| !files.is_empty())
                && !recent.contains_key(path)
            {
                recent.insert(path.clone(), legacy);
                cleaned = true;
            }
        }
        state.recent_files_by_workspace = (!recent.is_empty()).then_some(recent);

        if state
            .selected_workspace_path
            .as_deref()
            .is_some_and(|path| !exists(path))
        {
            state.selected_workspace_path = None;
            cleaned = true;
        }
        if let Some(hidden) = &mut state.hidden_workspace_paths {
            let before = hidden.len();
            hidden.retain(|path| exists(path));
            cleaned |= hidden.len() != before;
        }

        self.dirty |= cleaned;
        self.state = Some(state);
        self.state.as_ref()
    }

    fn ensure(&mut self) -> &mut SessionState {
        self.dirty = true;
        self.state.get_or_insert_with(SessionState::empty)
    }

    pub fn set_selected_workspace_path(&mut self, path: &str) {
        self.ensure().selected_workspace_path = Some(path.to_owned());
    }

    pub fn save_pane_state(&mut self, workspace_path: &str, pane_tree: PaneNodeState) {
        let state = self.ensure();
        let pr_state = state
            .workspaces
            .get(workspace_path)
            .and_then(|ws| ws.pr_state.clone());
        state.workspaces.insert(
            workspace_path.to_owned(),
            WorkspacePaneState {
                workspace_path: workspace_path.to_owned(),
                pane_tree,
                pr_state,
                recent_files: None,
            },
        );
        state.saved_at = now_iso();
    }

    pub fn pane_state(&self, workspace_path: &str) -> Option<&PaneNodeState> {
        Some(
            &self
                .state
                .as_ref()?
                .workspaces
                .get(workspace_path)?
                .pane_tree,
        )
    }

    /// Every workspace's saved layout.
    pub fn all_pane_states(&self) -> impl Iterator<Item = (&str, &PaneNodeState)> {
        self.state
            .iter()
            .flat_map(|state| state.workspaces.iter())
            .map(|(path, workspace)| (path.as_str(), &workspace.pane_tree))
    }

    /// Record the PR for a workspace that has a saved layout.
    pub fn save_pr_state(&mut self, workspace_path: &str, pr_state: Option<OpenPrState>) {
        if let Some(workspace) = self.ensure().workspaces.get_mut(workspace_path) {
            workspace.pr_state = pr_state;
        }
    }

    pub fn pr_state(&self, workspace_path: &str) -> Option<&OpenPrState> {
        self.state
            .as_ref()?
            .workspaces
            .get(workspace_path)?
            .pr_state
            .as_ref()
    }

    pub fn record_recent_file(&mut self, workspace_path: &str, file_path: &str) {
        if file_path.is_empty() {
            return;
        }
        let recent = self
            .ensure()
            .recent_files_by_workspace
            .get_or_insert_with(BTreeMap::new);
        let files = recent.entry(workspace_path.to_owned()).or_default();
        files.retain(|existing| existing != file_path);
        files.insert(0, file_path.to_owned());
        files.truncate(RECENT_FILES_LIMIT);
    }

    pub fn recent_files(&self, workspace_path: &str) -> &[String] {
        self.state
            .as_ref()
            .and_then(|state| {
                state
                    .recent_files_by_workspace
                    .as_ref()?
                    .get(workspace_path)
            })
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    pub fn save_file_tree_state(&mut self, file_tree: FileTreeSessionState) {
        self.ensure().file_tree = Some(file_tree);
    }

    pub fn file_tree_state(&self) -> Option<&FileTreeSessionState> {
        self.state.as_ref()?.file_tree.as_ref()
    }

    pub fn is_repo_collapsed(&self, repo_id: &str) -> bool {
        self.state
            .as_ref()
            .and_then(|state| state.collapsed_repo_ids.as_ref())
            .is_some_and(|ids| ids.iter().any(|id| id == repo_id))
    }

    /// Add or remove `item` in an optional list; true if the list changed.
    fn set_membership(list: &mut Option<Vec<String>>, item: &str, member: bool) -> bool {
        let items = list.get_or_insert_with(Vec::new);
        let present = items.iter().any(|existing| existing == item);
        match (member, present) {
            (true, false) => items.push(item.to_owned()),
            (false, true) => items.retain(|existing| existing != item),
            _ => return false,
        }
        true
    }

    pub fn set_repo_collapsed(&mut self, repo_id: &str, collapsed: bool) {
        let was_dirty = self.dirty;
        let changed =
            Self::set_membership(&mut self.ensure().collapsed_repo_ids, repo_id, collapsed);
        self.dirty = was_dirty || changed;
    }

    pub fn set_workspace_hidden(&mut self, workspace_path: &str, hidden: bool) {
        let was_dirty = self.dirty;
        let changed = Self::set_membership(
            &mut self.ensure().hidden_workspace_paths,
            workspace_path,
            hidden,
        );
        self.dirty = was_dirty || changed;
    }

    /// The session id of the first Claude tab saved for a workspace.
    pub fn first_claude_session_id(&self, workspace_path: &str) -> Option<&str> {
        self.pane_state(workspace_path)?
            .tabs()
            .into_iter()
            .filter(|tab| tab.kind == "claude")
            .find_map(|tab| tab.session_id.as_deref().filter(|id| !id.is_empty()))
    }

    fn for_each_tab_mut(&mut self, mut update: impl FnMut(&mut crate::pane::PaneTabState)) {
        if let Some(state) = &mut self.state {
            for workspace in state.workspaces.values_mut() {
                workspace.pane_tree.for_each_tab_mut(&mut update);
            }
        }
    }

    /// Record shell working directories, given terminal id → cwd.
    pub fn update_shell_cwds(&mut self, cwds: &HashMap<String, String>) {
        if self.state.is_none() || cwds.is_empty() {
            return;
        }
        self.for_each_tab_mut(|tab| {
            if let Some(cwd) = tab.terminal_id.as_ref().and_then(|id| cwds.get(id)) {
                tab.shell_cwd = Some(cwd.clone());
            }
        });
        self.dirty = true;
    }

    /// Stamp "done, not yet seen" on exactly the tabs whose terminals are in
    /// the set. Returns whether anything changed.
    pub fn update_unseen_done(&mut self, unseen_terminal_ids: &HashSet<String>) -> bool {
        let mut changed = false;
        self.for_each_tab_mut(|tab| {
            let Some(terminal_id) = &tab.terminal_id else {
                return;
            };
            let should = unseen_terminal_ids.contains(terminal_id);
            if should != (tab.unseen_done == Some(true)) {
                tab.unseen_done = should.then_some(true);
                changed = true;
            }
        });
        self.dirty |= changed;
        changed
    }

    /// Take scrollback that older builds saved inside the pane tree, keyed by
    /// terminal id, so it can be moved to the scrollback store.
    pub fn extract_inline_scrollback(&mut self) -> HashMap<String, InlineScrollback> {
        let mut extracted = HashMap::new();
        self.for_each_tab_mut(|tab| {
            if let Some(terminal_id) = &tab.terminal_id
                && let Some(scrollback) = tab.scrollback_content.take()
            {
                let entry = InlineScrollback {
                    scrollback,
                    cwd: tab.shell_cwd.clone(),
                };
                extracted.insert(terminal_id.clone(), entry);
            }
        });
        self.dirty |= !extracted.is_empty();
        extracted
    }

    /// Every terminal id referenced by a saved tab.
    pub fn terminal_ids(&self) -> BTreeSet<String> {
        self.all_pane_states()
            .flat_map(|(_, tree)| tree.tabs())
            .filter_map(|tab| tab.terminal_id.clone())
            .collect()
    }

    /// Follow a workspace whose directory was renamed.
    pub fn migrate_workspace_path(&mut self, old_path: &str, new_path: &str) {
        let Some(state) = &mut self.state else {
            return;
        };
        if let Some(mut workspace) = state.workspaces.remove(old_path) {
            workspace.workspace_path = new_path.to_owned();
            state.workspaces.insert(new_path.to_owned(), workspace);
        }
        if state.selected_workspace_path.as_deref() == Some(old_path) {
            state.selected_workspace_path = Some(new_path.to_owned());
        }
        for path in state.hidden_workspace_paths.iter_mut().flatten() {
            if path == old_path {
                *path = new_path.to_owned();
            }
        }
        self.dirty = true;
    }

    /// Write the state if it changed. On failure it stays dirty, so a later
    /// flush retries.
    pub fn flush(&mut self) -> std::io::Result<()> {
        let Some(state) = self.state.as_ref().filter(|_| self.dirty) else {
            return Ok(());
        };
        let serialized = serde_json::to_vec_pretty(state).expect("session state serializes");
        write_atomic(&self.file, &serialized)?;
        self.dirty = false;
        Ok(())
    }

    /// The bytes to write if the state changed, with where they go. Marks
    /// the state clean; if the write then fails, call [`Self::mark_dirty`].
    /// This lets the owner serialize cheaply and do the I/O elsewhere.
    pub fn take_pending_write(&mut self) -> Option<(PathBuf, Vec<u8>)> {
        let state = self.state.as_ref().filter(|_| self.dirty)?;
        let serialized = serde_json::to_vec_pretty(state).expect("session state serializes");
        self.dirty = false;
        Some((self.file.clone(), serialized))
    }

    pub fn mark_dirty(&mut self) {
        self.dirty = self.state.is_some();
    }

    fn rename_corrupt_file(&self) {
        let timestamp = now_iso().replace(':', "-");
        let corrupt = self
            .file
            .with_file_name(format!("session-state.{timestamp}.corrupt"));
        let _ = std::fs::rename(&self.file, corrupt);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn leaf(tabs: Value) -> PaneNodeState {
        serde_json::from_value(
            json!({ "type": "leaf", "pane": { "tabs": tabs, "selectedTabIndex": 0 } }),
        )
        .unwrap()
    }

    fn shell(terminal_id: &str) -> Value {
        json!({ "kind": "shell", "label": "Shell", "terminalId": terminal_id })
    }

    struct Fixture {
        dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                dir: tempfile::tempdir().unwrap(),
            }
        }
        fn store(&self) -> SessionStateStore {
            SessionStateStore::at(self.dir.path().join("session-state.json"))
        }
        /// A directory that exists, standing in for a workspace.
        fn workspace(&self, name: &str) -> String {
            let path = self.dir.path().join(name);
            std::fs::create_dir_all(&path).unwrap();
            path.to_string_lossy().into_owned()
        }
        fn reloaded(&self) -> SessionStateStore {
            let mut store = self.store();
            store.load();
            store
        }
    }

    #[test]
    fn filters_to_known_workspaces_without_changing_the_saved_state() {
        let state: SessionState = serde_json::from_value(json!({
            "version": 1,
            "savedAt": "2026-01-01T00:00:00.000Z",
            "selectedWorkspacePath": "/ws/gone",
            "workspaces": {
                "/ws/a": { "workspacePath": "/ws/a", "paneTree": leaf(json!([shell("t1")])) },
                "/ws/gone": { "workspacePath": "/ws/gone", "paneTree": leaf(json!([shell("t2")])) },
            },
            "hiddenWorkspacePaths": ["/ws/a", "/ws/gone"],
            "fileTree": {
                "expandedWorkspacePaths": ["/ws/a", "/ws/gone"],
                "expandedDirs": ["/ws/a/src", "/ws/ab/src", "/ws/gone/src"],
                "cursor": "file:/ws/gone/src/main.ts",
            },
        }))
        .unwrap();
        let original = state.clone();

        let filtered = state.filtered_for_known_workspaces(["/ws/a"]);
        assert_eq!(filtered.workspaces.keys().collect::<Vec<_>>(), ["/ws/a"]);
        assert_eq!(filtered.selected_workspace_path, None);
        assert_eq!(
            filtered.hidden_workspace_paths.as_deref(),
            Some(&["/ws/a".to_owned()][..])
        );
        let file_tree = filtered.file_tree.unwrap();
        assert_eq!(file_tree.expanded_workspace_paths.unwrap(), ["/ws/a"]);
        assert_eq!(
            file_tree.expanded_dirs.unwrap(),
            ["/ws/a/src"],
            "/ws/ab is not under /ws/a"
        );
        assert_eq!(file_tree.cursor, None);
        assert_eq!(state, original);
    }

    #[test]
    fn keeps_a_known_selection_and_cursors_under_known_workspaces() {
        let with_cursor = |cursor: &str| -> Option<String> {
            let state: SessionState = serde_json::from_value(json!({
                "version": 1,
                "selectedWorkspacePath": "/ws/a",
                "workspaces": {},
                "fileTree": { "cursor": cursor },
            }))
            .unwrap();
            let filtered = state.filtered_for_known_workspaces(["/ws/a"]);
            assert_eq!(filtered.selected_workspace_path.as_deref(), Some("/ws/a"));
            filtered.file_tree.unwrap().cursor
        };
        assert_eq!(
            with_cursor("dir:/ws/a/src").as_deref(),
            Some("dir:/ws/a/src")
        );
        assert_eq!(
            with_cursor("workspace:/ws/a").as_deref(),
            Some("workspace:/ws/a")
        );
        assert_eq!(
            with_cursor("repo:anything").as_deref(),
            Some("repo:anything")
        );
        assert_eq!(
            with_cursor("/ws/a/README.md").as_deref(),
            Some("/ws/a/README.md")
        );
        assert_eq!(with_cursor("file:/elsewhere/x"), None);
    }

    #[test]
    fn collapsed_repos_persist_and_uncollapse() {
        let fixture = Fixture::new();
        let mut store = fixture.store();
        store.set_repo_collapsed("repo-1", true);
        store.set_repo_collapsed("repo-2", true);
        store.flush().unwrap();

        let mut store = fixture.reloaded();
        assert!(store.is_repo_collapsed("repo-1") && store.is_repo_collapsed("repo-2"));
        assert!(!store.is_dirty());
        store.set_repo_collapsed("repo-1", true);
        assert!(!store.is_dirty(), "no change, nothing to write");
        store.set_repo_collapsed("repo-1", false);
        store.flush().unwrap();
        let store = fixture.reloaded();
        assert!(!store.is_repo_collapsed("repo-1") && store.is_repo_collapsed("repo-2"));
    }

    #[test]
    fn hidden_workspaces_persist_follow_renames_and_drop_when_gone() {
        let fixture = Fixture::new();
        let (old, new, doomed) = (
            fixture.workspace("old"),
            fixture.workspace("new"),
            fixture.workspace("doomed"),
        );
        let mut store = fixture.store();
        store.set_workspace_hidden(&old, true);
        store.set_workspace_hidden(&doomed, true);
        store.save_pane_state(&old, leaf(json!([shell("t1")])));
        store.set_selected_workspace_path(&old);
        store.migrate_workspace_path(&old, &new);
        store.flush().unwrap();

        std::fs::remove_dir(&doomed).unwrap();
        let mut store = fixture.reloaded();
        let state = store.state().unwrap();
        assert_eq!(
            state.hidden_workspace_paths.as_deref(),
            Some(&[new.clone()][..])
        );
        assert_eq!(state.selected_workspace_path.as_deref(), Some(new.as_str()));
        assert_eq!(state.workspaces[&new].workspace_path, new);
        assert!(store.is_dirty(), "the stale entry still needs writing out");
        store.flush().unwrap();
        assert!(!fixture.reloaded().is_dirty());
    }

    #[test]
    fn workspaces_whose_directories_are_gone_are_dropped_on_load() {
        let fixture = Fixture::new();
        let kept = fixture.workspace("kept");
        let mut store = fixture.store();
        store.save_pane_state(&kept, leaf(json!([shell("t1")])));
        store.save_pane_state("/definitely/not/here", leaf(json!([shell("t2")])));
        store.set_selected_workspace_path("/definitely/not/here");
        store.flush().unwrap();

        let store = fixture.reloaded();
        let state = store.state().unwrap();
        assert_eq!(state.workspaces.keys().collect::<Vec<_>>(), [&kept]);
        assert_eq!(state.selected_workspace_path, None);
    }

    #[test]
    fn inline_scrollback_is_extracted_once() {
        let fixture = Fixture::new();
        let workspace = fixture.workspace("ws");
        let mut store = fixture.store();
        let tree: PaneNodeState = serde_json::from_value(json!({
            "type": "split",
            "ratios": [0.5, 0.5],
            "children": [
                leaf(json!([{ "kind": "shell", "label": "A", "terminalId": "t1", "scrollbackContent": "one", "shellCwd": "/tmp" }])),
                leaf(json!([
                    { "kind": "shell", "label": "B", "terminalId": "t2", "scrollbackContent": "two" },
                    { "kind": "browser", "label": "Web" },
                ])),
            ],
        }))
        .unwrap();
        store.save_pane_state(&workspace, tree);
        store.flush().unwrap();

        let extracted = store.extract_inline_scrollback();
        assert_eq!(extracted.len(), 2);
        assert_eq!(
            extracted["t1"],
            InlineScrollback {
                scrollback: "one".into(),
                cwd: Some("/tmp".into())
            }
        );
        assert_eq!(extracted["t2"].cwd, None);
        assert!(store.is_dirty());
        assert!(store.extract_inline_scrollback().is_empty());
        assert_eq!(
            store.terminal_ids().into_iter().collect::<Vec<_>>(),
            ["t1", "t2"]
        );
    }

    #[test]
    fn a_failed_flush_stays_dirty_and_a_later_one_succeeds() {
        let fixture = Fixture::new();
        let blocker = fixture.dir.path().join("blocker");
        std::fs::write(&blocker, "a file where a directory is needed").unwrap();
        let mut store = SessionStateStore::at(blocker.join("session-state.json"));
        store.set_repo_collapsed("repo", true);
        assert!(store.flush().is_err());
        assert!(store.is_dirty());

        std::fs::remove_file(&blocker).unwrap();
        store.flush().unwrap();
        assert!(!store.is_dirty());
        assert!(blocker.join("session-state.json").exists());
    }

    #[test]
    fn unseen_done_markers_persist_and_clear() {
        let fixture = Fixture::new();
        let workspace = fixture.workspace("ws");
        let mut store = fixture.store();
        store.save_pane_state(&workspace, leaf(json!([shell("t1"), shell("t2")])));
        assert!(store.update_unseen_done(&HashSet::from(["t2".to_owned()])));
        assert!(!store.update_unseen_done(&HashSet::from(["t2".to_owned()])));
        store.flush().unwrap();

        let mut store = fixture.reloaded();
        let unseen = |store: &SessionStateStore| -> Vec<bool> {
            store
                .pane_state(&workspace)
                .unwrap()
                .tabs()
                .iter()
                .map(|t| t.unseen_done == Some(true))
                .collect()
        };
        assert_eq!(unseen(&store), [false, true]);
        assert!(store.update_unseen_done(&HashSet::new()));
        store.flush().unwrap();
        assert_eq!(unseen(&fixture.reloaded()), [false, false]);
        let raw = std::fs::read_to_string(fixture.dir.path().join("session-state.json")).unwrap();
        assert!(!raw.contains("unseenDone"));
    }

    #[test]
    fn recent_files_are_most_recent_first_capped_and_migrated_from_the_old_place() {
        let fixture = Fixture::new();
        let workspace = fixture.workspace("ws");
        let file = json!({
            "version": 1,
            "workspaces": {
                &workspace: {
                    "workspacePath": &workspace,
                    "paneTree": leaf(json!([shell("t1")])),
                    "recentFiles": ["/old/a", "/old/b"],
                    "prState": { "prURL": "https://example.test/pr/1", "bookmarkName": "feature" },
                },
            },
        });
        std::fs::write(
            fixture.dir.path().join("session-state.json"),
            file.to_string(),
        )
        .unwrap();

        let mut store = fixture.reloaded();
        assert_eq!(store.recent_files(&workspace), ["/old/a", "/old/b"]);
        assert!(store.is_dirty());
        store.record_recent_file(&workspace, "/old/b");
        store.record_recent_file(&workspace, "");
        assert_eq!(store.recent_files(&workspace), ["/old/b", "/old/a"]);
        for i in 0..60 {
            store.record_recent_file(&workspace, &format!("/f/{i}"));
        }
        assert_eq!(store.recent_files(&workspace).len(), 50);
        assert_eq!(store.recent_files(&workspace)[0], "/f/59");

        // Saving a layout keeps the PR and the recent files.
        store.save_pane_state(&workspace, leaf(json!([shell("t9")])));
        assert_eq!(
            store.pr_state(&workspace).unwrap().bookmark_name.as_deref(),
            Some("feature")
        );
        store.save_pr_state(&workspace, None);
        store.flush().unwrap();
        let store = fixture.reloaded();
        assert_eq!(store.pr_state(&workspace), None);
        assert_eq!(store.recent_files(&workspace).len(), 50);
    }

    #[test]
    fn finds_the_first_claude_session() {
        let fixture = Fixture::new();
        let mut store = fixture.store();
        store.save_pane_state(
            "/ws",
            leaf(json!([
                shell("t1"),
                { "kind": "claude", "label": "No session yet", "terminalId": "t2" },
                { "kind": "claude", "label": "Claude", "terminalId": "t3", "sessionId": "abc" },
            ])),
        );
        assert_eq!(store.first_claude_session_id("/ws"), Some("abc"));
        assert_eq!(store.first_claude_session_id("/other"), None);

        store.update_shell_cwds(&HashMap::from([("t1".to_owned(), "/somewhere".to_owned())]));
        assert_eq!(
            store.pane_state("/ws").unwrap().tabs()[0]
                .shell_cwd
                .as_deref(),
            Some("/somewhere")
        );
    }

    #[test]
    fn corrupt_and_newer_files_are_not_loaded() {
        let fixture = Fixture::new();
        let file = fixture.dir.path().join("session-state.json");

        std::fs::write(
            &file,
            json!({ "version": 99, "workspaces": {} }).to_string(),
        )
        .unwrap();
        assert!(fixture.store().load().is_none());
        assert!(file.exists(), "a newer version's file is left alone");

        std::fs::write(&file, "{ definitely not json").unwrap();
        assert!(fixture.store().load().is_none());
        assert!(!file.exists());
        let renamed: Vec<_> = std::fs::read_dir(fixture.dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter(|name| name.ends_with(".corrupt"))
            .collect();
        assert_eq!(renamed.len(), 1);
    }

    #[test]
    fn one_unreadable_workspace_does_not_lose_the_others_or_unknown_keys() {
        let fixture = Fixture::new();
        let workspace = fixture.workspace("ws");
        let file = json!({
            "version": 1,
            "fromANewerBuild": { "keep": "me" },
            "workspaces": {
                &workspace: { "workspacePath": &workspace, "paneTree": leaf(json!([shell("t1")])) },
                "/broken": { "workspacePath": "/broken", "paneTree": { "type": "mystery" } },
            },
        });
        std::fs::write(
            fixture.dir.path().join("session-state.json"),
            file.to_string(),
        )
        .unwrap();
        let mut store = fixture.reloaded();
        assert_eq!(store.state().unwrap().workspaces.len(), 1);
        store.set_repo_collapsed("r", true);
        store.flush().unwrap();
        let raw: Value = serde_json::from_slice(
            &std::fs::read(fixture.dir.path().join("session-state.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(raw["fromANewerBuild"], json!({ "keep": "me" }));
    }
}
