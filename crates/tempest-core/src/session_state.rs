//! `session-state.json`: what was open when Tempest last ran. Pane layouts
//! per worktree, the selected worktree, sidebar and file-tree state, and
//! recently opened files.
//!
//! Its keys still say "workspace" (`workspaces`, `workspacePath`, ...): the
//! file keeps the shape tempest2 and older builds wrote, from before
//! worktrees were called that.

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

/// The pull request opened from a worktree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenPrState {
    /// jj only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bookmark_name: Option<String>,
    #[serde(rename = "prURL")]
    pub pr_url: String,
    /// The user chose it, or opened it with Tempest: it stays, wherever the
    /// branch is pushed. Others were found by the branch's name.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub linked: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreePaneState {
    #[serde(rename = "workspacePath")]
    pub worktree_path: String,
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
    #[serde(rename = "workspaces")]
    Worktrees,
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
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "expandedWorkspacePaths")]
    pub expanded_worktree_paths: Option<Vec<String>>,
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

fn is_false(value: &bool) -> bool {
    !*value
}

/// Saved window geometry, in display-relative coordinates (matching GPUI's
/// `WindowBounds`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowFrameState {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    #[serde(default, skip_serializing_if = "is_false")]
    pub maximized: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub fullscreen: bool,
}

impl WindowFrameState {
    /// Whether the frame has finite coordinates and a usable size.
    pub fn is_valid(&self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.width >= 320.0
            && self.height >= 240.0
    }
}

/// One open Tempest window. Kept under the top-level `windows` key so builds
/// without multi-window (and tempest2) ignore it as an unknown key and carry
/// it across saves without losing it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowSessionState {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "workspacePath")]
    pub worktree_path: Option<String>,
    /// True when this window holds tabs popped out from `worktree_path` into
    /// their own pane tree (`pane_tree`) rather than owning the worktree's
    /// primary tree under `workspaces`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub detached: bool,
    /// Present for detached windows, whose tabs live outside `workspaces[worktree_path]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_tree: Option<PaneNodeState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame: Option<WindowFrameState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidebar_visible: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidebar_width: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_panel_visible: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_panel_width: Option<f32>,
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Read windows leniently: a non-array value under `windows` (e.g. from another
/// build or tool) is ignored rather than failing whole-file deserialization, and
/// unreadable individual entries do not drop the rest.
fn lenient_windows<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<WindowSessionState>>, D::Error> {
    let raw = Option::<Value>::deserialize(deserializer)?;
    match raw {
        Some(Value::Array(items)) => Ok(Some(
            items.into_iter().filter_map(|item| serde_json::from_value(item).ok()).collect(),
        )),
        _ => Ok(None),
    }
}

/// Read manual worktree order leniently: a malformed value under
/// `worktreeOrderByRepo` is ignored rather than failing whole-file load, and
/// non-string or duplicate paths inside each repo list are dropped.
fn lenient_worktree_order<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<BTreeMap<String, Vec<String>>>, D::Error> {
    let raw = Option::<Value>::deserialize(deserializer)?;
    let Some(Value::Object(map)) = raw else {
        return Ok(None);
    };
    let mut result = BTreeMap::new();
    for (repo_path, value) in map {
        if repo_path.is_empty() {
            continue;
        }
        let Some(items) = value.as_array() else {
            continue;
        };
        let mut unique = Vec::new();
        for path in items.iter().filter_map(Value::as_str) {
            if !path.is_empty() && !unique.iter().any(|existing| existing == path) {
                unique.push(path.to_owned());
            }
        }
        if !unique.is_empty() {
            result.insert(repo_path, unique);
        }
    }
    Ok((!result.is_empty()).then_some(result))
}

/// Read worktrees one by one, so one unreadable layout does not lose the rest.
fn lenient_worktrees<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, WorktreePaneState>, D::Error> {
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
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "selectedWorkspacePath")]
    pub selected_worktree_path: Option<String>,
    #[serde(default, rename = "workspaces", deserialize_with = "lenient_worktrees")]
    pub worktrees: BTreeMap<String, WorktreePaneState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collapsed_repo_ids: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "hiddenWorkspacePaths")]
    pub hidden_worktree_paths: Option<Vec<String>>,
    /// Manual sidebar ordering of worktrees per repository (`repo_path -> [worktree_path, ...]`).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_worktree_order"
    )]
    pub worktree_order_by_repo: Option<BTreeMap<String, Vec<String>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_tree: Option<FileTreeSessionState>,
    /// Most recently opened files per worktree, newest first. Kept outside
    /// `worktrees` so saving a pane layout cannot overwrite it.
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "recentFilesByWorkspace")]
    pub recent_files_by_worktree: Option<BTreeMap<String, Vec<String>>>,
    /// Open windows (frame, display, worktree, and detached panes).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_windows"
    )]
    pub windows: Option<Vec<WindowSessionState>>,
    /// Keys this version does not interpret, written back as read.
    #[serde(flatten)]
    pub unknown: Map<String, Value>,
}

impl SessionState {
    /// Whether a later Tempest wrote it: this one ignores such a file.
    pub fn is_too_new(&self) -> bool {
        self.version > CURRENT_VERSION
    }

    /// Drop what names a local worktree whose directory is gone, as Tempest
    /// does when it reads the file: its tabs, and any detached window of
    /// it, are not restored. A folder on another machine, or a cloud session,
    /// cannot be looked for from here; it goes when the user takes it out of
    /// the sidebar.
    /// Whether anything was dropped.
    pub fn drop_missing_worktrees(&mut self) -> bool {
        let exists =
            |path: &str| !crate::cloud_worktrees::is_local_path(path) || Path::new(path).exists();
        let mut cleaned = false;

        let before = self.worktrees.len();
        self.worktrees.retain(|path, _| exists(path));
        cleaned |= self.worktrees.len() != before;

        if self.selected_worktree_path.as_deref().is_some_and(|path| !exists(path)) {
            self.selected_worktree_path = None;
            cleaned = true;
        }
        if let Some(hidden) = &mut self.hidden_worktree_paths {
            let before = hidden.len();
            hidden.retain(|path| exists(path));
            cleaned |= hidden.len() != before;
        }
        if let Some(orders) = &mut self.worktree_order_by_repo {
            let before_repos = orders.len();
            let mut mutated = false;
            orders.retain(|_, paths| {
                let before = paths.len();
                paths.retain(|path| exists(path));
                mutated |= paths.len() != before;
                !paths.is_empty()
            });
            cleaned |= mutated || orders.len() != before_repos;
            if orders.is_empty() {
                self.worktree_order_by_repo = None;
            }
        }
        if let Some(windows) = &mut self.windows {
            let before = windows.len();
            let mut mutated = false;
            windows.retain_mut(|window| {
                if let Some(path) = window.worktree_path.as_deref()
                    && !exists(path)
                {
                    if window.detached {
                        return false;
                    }
                    window.worktree_path = None;
                    mutated = true;
                }
                true
            });
            cleaned |= mutated || windows.len() != before;
        }
        cleaned
    }

    fn empty() -> Self {
        Self {
            version: CURRENT_VERSION,
            saved_at: now_iso(),
            selected_worktree_path: None,
            worktrees: BTreeMap::new(),
            collapsed_repo_ids: None,
            hidden_worktree_paths: None,
            worktree_order_by_repo: None,
            file_tree: None,
            recent_files_by_worktree: None,
            windows: None,
            unknown: Map::new(),
        }
    }

    /// A copy limited to worktrees that still exist in the app, for
    /// restoring the UI. The saved state itself is left as it is.
    pub fn filtered_for_known_worktrees<'a>(
        &self,
        known_worktree_paths: impl IntoIterator<Item = &'a str>,
    ) -> SessionState {
        let known: HashSet<&str> = known_worktree_paths.into_iter().collect();
        let is_known_path = |path: &str| {
            known.iter().any(|worktree| {
                path == *worktree
                    || path.strip_prefix(worktree).is_some_and(|rest| rest.starts_with('/'))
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
        filtered.worktrees.retain(|path, _| known.contains(path.as_str()));
        filtered.selected_worktree_path =
            filtered.selected_worktree_path.filter(|path| known.contains(path.as_str()));
        if let Some(hidden) = &mut filtered.hidden_worktree_paths {
            hidden.retain(|path| known.contains(path.as_str()));
        }
        if let Some(orders) = &mut filtered.worktree_order_by_repo {
            orders.retain(|_, paths| {
                paths.retain(|path| known.contains(path.as_str()));
                !paths.is_empty()
            });
            if orders.is_empty() {
                filtered.worktree_order_by_repo = None;
            }
        }
        if let Some(file_tree) = &mut filtered.file_tree {
            if let Some(expanded) = &mut file_tree.expanded_worktree_paths {
                expanded.retain(|path| known.contains(path.as_str()));
            }
            if let Some(expanded) = &mut file_tree.expanded_dirs {
                expanded.retain(|path| is_known_path(path));
            }
            file_tree.cursor = file_tree.cursor.take().filter(|cursor| is_known_cursor(cursor));
        }
        if let Some(windows) = &mut filtered.windows {
            windows.retain_mut(|window| {
                if let Some(path) = window.worktree_path.as_deref()
                    && !known.contains(path)
                {
                    if window.detached {
                        return false;
                    }
                    window.worktree_path = None;
                }
                true
            });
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
        Self { file: file.into(), state: None, dirty: false }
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

    /// Read the file, once. Worktrees whose directories are gone are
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
        if state.is_too_new() {
            return None;
        }

        let mut cleaned = state.drop_missing_worktrees();

        let mut recent = state.recent_files_by_worktree.take().unwrap_or_default();
        for (path, worktree) in &mut state.worktrees {
            if let Some(legacy) = worktree.recent_files.take().filter(|files| !files.is_empty())
                && !recent.contains_key(path)
            {
                recent.insert(path.clone(), legacy);
                cleaned = true;
            }
        }
        state.recent_files_by_worktree = (!recent.is_empty()).then_some(recent);

        self.dirty |= cleaned;
        self.state = Some(state);
        self.state.as_ref()
    }

    fn ensure(&mut self) -> &mut SessionState {
        self.dirty = true;
        self.state.get_or_insert_with(SessionState::empty)
    }

    pub fn set_selected_worktree_path(&mut self, path: &str) {
        self.ensure().selected_worktree_path = Some(path.to_owned());
    }

    pub fn save_windows(&mut self, windows: Vec<WindowSessionState>) {
        let state = self.ensure();
        state.windows = (!windows.is_empty()).then_some(windows);
        state.saved_at = now_iso();
    }

    pub fn windows(&self) -> &[WindowSessionState] {
        self.state.as_ref().and_then(|state| state.windows.as_deref()).unwrap_or_default()
    }

    pub fn save_pane_state(&mut self, worktree_path: &str, pane_tree: PaneNodeState) {
        let state = self.ensure();
        let pr_state = state.worktrees.get(worktree_path).and_then(|ws| ws.pr_state.clone());
        state.worktrees.insert(
            worktree_path.to_owned(),
            WorktreePaneState {
                worktree_path: worktree_path.to_owned(),
                pane_tree,
                pr_state,
                recent_files: None,
            },
        );
        state.saved_at = now_iso();
    }

    pub fn pane_state(&self, worktree_path: &str) -> Option<&PaneNodeState> {
        Some(&self.state.as_ref()?.worktrees.get(worktree_path)?.pane_tree)
    }

    /// Every worktree's saved layout.
    pub fn all_pane_states(&self) -> impl Iterator<Item = (&str, &PaneNodeState)> {
        self.state
            .iter()
            .flat_map(|state| state.worktrees.iter())
            .map(|(path, worktree)| (path.as_str(), &worktree.pane_tree))
    }

    /// Record the PR for a worktree that has a saved layout.
    pub fn save_pr_state(&mut self, worktree_path: &str, pr_state: Option<OpenPrState>) {
        if let Some(worktree) = self.ensure().worktrees.get_mut(worktree_path) {
            worktree.pr_state = pr_state;
        }
    }

    pub fn pr_state(&self, worktree_path: &str) -> Option<&OpenPrState> {
        self.state.as_ref()?.worktrees.get(worktree_path)?.pr_state.as_ref()
    }

    pub fn record_recent_file(&mut self, worktree_path: &str, file_path: &str) {
        if file_path.is_empty() {
            return;
        }
        let recent = self.ensure().recent_files_by_worktree.get_or_insert_with(BTreeMap::new);
        let files = recent.entry(worktree_path.to_owned()).or_default();
        files.retain(|existing| existing != file_path);
        files.insert(0, file_path.to_owned());
        files.truncate(RECENT_FILES_LIMIT);
    }

    pub fn recent_files(&self, worktree_path: &str) -> &[String] {
        self.state
            .as_ref()
            .and_then(|state| state.recent_files_by_worktree.as_ref()?.get(worktree_path))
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

    /// Forget a worktree's saved tabs and recent files.
    pub fn forget_worktree(&mut self, worktree_path: &str) {
        let Some(state) = &mut self.state else { return };
        let mut changed = state.worktrees.remove(worktree_path).is_some();
        if let Some(recent) = &mut state.recent_files_by_worktree {
            changed |= recent.remove(worktree_path).is_some();
        }
        changed |= Self::set_membership(&mut state.hidden_worktree_paths, worktree_path, false);
        changed |= Self::remove_from_order_map(&mut state.worktree_order_by_repo, worktree_path);
        if state.selected_worktree_path.as_deref() == Some(worktree_path) {
            state.selected_worktree_path = None;
            changed = true;
        }
        if let Some(windows) = &mut state.windows {
            let before = windows.len();
            windows.retain_mut(|window| {
                if window.worktree_path.as_deref() == Some(worktree_path) {
                    if window.detached {
                        changed = true;
                        return false;
                    }
                    window.worktree_path = None;
                    changed = true;
                }
                true
            });
            changed |= windows.len() != before;
        }
        self.dirty |= changed;
    }

    pub fn set_worktree_hidden(&mut self, worktree_path: &str, hidden: bool) {
        let was_dirty = self.dirty;
        let changed =
            Self::set_membership(&mut self.ensure().hidden_worktree_paths, worktree_path, hidden);
        self.dirty = was_dirty || changed;
    }

    /// Manual worktree order saved for `repo_path`, if any.
    pub fn worktree_order(&self, repo_path: &str) -> &[String] {
        self.state
            .as_ref()
            .and_then(|state| state.worktree_order_by_repo.as_ref())
            .and_then(|orders| orders.get(repo_path))
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    /// Save the manual worktree order for `repo_path`.
    pub fn set_worktree_order(&mut self, repo_path: &str, paths: Vec<String>) {
        let mut unique = Vec::with_capacity(paths.len());
        for path in paths {
            if !path.is_empty() && !unique.iter().any(|existing| existing == &path) {
                unique.push(path);
            }
        }
        if self.worktree_order(repo_path) == unique.as_slice() {
            return;
        }
        let orders = self.ensure().worktree_order_by_repo.get_or_insert_with(BTreeMap::new);
        if unique.is_empty() {
            orders.remove(repo_path);
            if orders.is_empty() {
                self.ensure().worktree_order_by_repo = None;
            }
        } else {
            orders.insert(repo_path.to_owned(), unique);
        }
        self.dirty = true;
    }

    fn remove_from_order_map(
        orders: &mut Option<BTreeMap<String, Vec<String>>>,
        worktree_path: &str,
    ) -> bool {
        let Some(map) = orders else {
            return false;
        };
        let before_repos = map.len();
        let mut mutated = false;
        map.retain(|_, paths| {
            let before = paths.len();
            paths.retain(|path| path != worktree_path);
            mutated |= paths.len() != before;
            !paths.is_empty()
        });
        let changed = mutated || map.len() != before_repos;
        if map.is_empty() {
            *orders = None;
        }
        changed
    }

    /// Remove an archived or deleted worktree from saved manual ordering
    /// without disturbing other session state (such as preserved dirty windows).
    pub fn remove_worktree_from_order(&mut self, worktree_path: &str) -> bool {
        let Some(state) = &mut self.state else {
            return false;
        };
        let changed = Self::remove_from_order_map(&mut state.worktree_order_by_repo, worktree_path);
        self.dirty |= changed;
        changed
    }

    /// Drop any saved manual worktree order for a removed repository.
    pub fn forget_repo_worktree_order(&mut self, repo_path: &str) {
        let Some(state) = &mut self.state else { return };
        let Some(orders) = &mut state.worktree_order_by_repo else { return };
        if orders.remove(repo_path).is_some() {
            if orders.is_empty() {
                state.worktree_order_by_repo = None;
            }
            self.dirty = true;
        }
    }

    /// The session id of the first Claude tab saved for a worktree.
    pub fn first_claude_session_id(&self, worktree_path: &str) -> Option<&str> {
        self.pane_state(worktree_path)?
            .tabs()
            .into_iter()
            .filter(|tab| tab.kind == "claude")
            .find_map(|tab| tab.session_id.as_deref().filter(|id| !id.is_empty()))
    }

    fn for_each_tab_mut(&mut self, mut update: impl FnMut(&mut crate::pane::PaneTabState)) {
        if let Some(state) = &mut self.state {
            for worktree in state.worktrees.values_mut() {
                worktree.pane_tree.for_each_tab_mut(&mut update);
            }
            for window in state.windows.iter_mut().flatten() {
                if let Some(tree) = &mut window.pane_tree {
                    tree.for_each_tab_mut(&mut update);
                }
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
                let entry = InlineScrollback { scrollback, cwd: tab.shell_cwd.clone() };
                extracted.insert(terminal_id.clone(), entry);
            }
        });
        self.dirty |= !extracted.is_empty();
        extracted
    }

    /// Every terminal id referenced by a saved tab (including detached windows).
    pub fn terminal_ids(&self) -> BTreeSet<String> {
        let mut ids: BTreeSet<String> = self
            .all_pane_states()
            .flat_map(|(_, tree)| tree.tabs())
            .filter_map(|tab| tab.terminal_id.clone())
            .collect();
        for window in self.windows() {
            if let Some(tree) = &window.pane_tree {
                ids.extend(tree.tabs().into_iter().filter_map(|tab| tab.terminal_id.clone()));
            }
        }
        ids
    }

    /// Follow a worktree whose directory was renamed.
    pub fn migrate_worktree_path(&mut self, old_path: &str, new_path: &str) {
        let Some(state) = &mut self.state else {
            return;
        };
        if let Some(mut worktree) = state.worktrees.remove(old_path) {
            worktree.worktree_path = new_path.to_owned();
            state.worktrees.insert(new_path.to_owned(), worktree);
        }
        if state.selected_worktree_path.as_deref() == Some(old_path) {
            state.selected_worktree_path = Some(new_path.to_owned());
        }
        for path in state.hidden_worktree_paths.iter_mut().flatten() {
            if path == old_path {
                *path = new_path.to_owned();
            }
        }
        if let Some(orders) = &mut state.worktree_order_by_repo
            && old_path != new_path
        {
            orders.retain(|_, paths| {
                // Drop any stale destination slot first so the renamed worktree
                // keeps its own manual position rather than jumping to the old slot.
                paths.retain(|path| path != new_path);
                let mut seen = HashSet::new();
                for path in paths.iter_mut() {
                    if path == old_path {
                        *path = new_path.to_owned();
                    }
                }
                paths.retain(|path| seen.insert(path.clone()));
                !paths.is_empty()
            });
            if orders.is_empty() {
                state.worktree_order_by_repo = None;
            }
        }
        for window in state.windows.iter_mut().flatten() {
            if window.worktree_path.as_deref() == Some(old_path) {
                window.worktree_path = Some(new_path.to_owned());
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
        let corrupt = self.file.with_file_name(format!("session-state.{timestamp}.corrupt"));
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
            Self { dir: tempfile::tempdir().unwrap() }
        }
        fn store(&self) -> SessionStateStore {
            SessionStateStore::at(self.dir.path().join("session-state.json"))
        }
        /// A directory that exists, standing in for a worktree.
        fn worktree(&self, name: &str) -> String {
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
    fn filters_to_known_worktrees_without_changing_the_saved_state() {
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

        let filtered = state.filtered_for_known_worktrees(["/ws/a"]);
        assert_eq!(filtered.worktrees.keys().collect::<Vec<_>>(), ["/ws/a"]);
        assert_eq!(filtered.selected_worktree_path, None);
        assert_eq!(filtered.hidden_worktree_paths.as_deref(), Some(&["/ws/a".to_owned()][..]));
        let file_tree = filtered.file_tree.unwrap();
        assert_eq!(file_tree.expanded_worktree_paths.unwrap(), ["/ws/a"]);
        assert_eq!(file_tree.expanded_dirs.unwrap(), ["/ws/a/src"], "/ws/ab is not under /ws/a");
        assert_eq!(file_tree.cursor, None);
        assert_eq!(state, original);
    }

    #[test]
    fn keeps_a_known_selection_and_cursors_under_known_worktrees() {
        let with_cursor = |cursor: &str| -> Option<String> {
            let state: SessionState = serde_json::from_value(json!({
                "version": 1,
                "selectedWorkspacePath": "/ws/a",
                "workspaces": {},
                "fileTree": { "cursor": cursor },
            }))
            .unwrap();
            let filtered = state.filtered_for_known_worktrees(["/ws/a"]);
            assert_eq!(filtered.selected_worktree_path.as_deref(), Some("/ws/a"));
            filtered.file_tree.unwrap().cursor
        };
        assert_eq!(with_cursor("dir:/ws/a/src").as_deref(), Some("dir:/ws/a/src"));
        assert_eq!(with_cursor("workspace:/ws/a").as_deref(), Some("workspace:/ws/a"));
        assert_eq!(with_cursor("repo:anything").as_deref(), Some("repo:anything"));
        assert_eq!(with_cursor("/ws/a/README.md").as_deref(), Some("/ws/a/README.md"));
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
    fn hidden_worktrees_persist_follow_renames_and_drop_when_gone() {
        let fixture = Fixture::new();
        let (old, new, doomed) =
            (fixture.worktree("old"), fixture.worktree("new"), fixture.worktree("doomed"));
        let mut store = fixture.store();
        store.set_worktree_hidden(&old, true);
        store.set_worktree_hidden(&doomed, true);
        store.save_pane_state(&old, leaf(json!([shell("t1")])));
        store.set_selected_worktree_path(&old);
        store.migrate_worktree_path(&old, &new);
        store.flush().unwrap();

        std::fs::remove_dir(&doomed).unwrap();
        let mut store = fixture.reloaded();
        let state = store.state().unwrap();
        assert_eq!(state.hidden_worktree_paths.as_deref(), Some(&[new.clone()][..]));
        assert_eq!(state.selected_worktree_path.as_deref(), Some(new.as_str()));
        assert_eq!(state.worktrees[&new].worktree_path, new);
        assert!(store.is_dirty(), "the stale entry still needs writing out");
        store.flush().unwrap();
        assert!(!fixture.reloaded().is_dirty());
    }

    #[test]
    fn worktrees_whose_directories_are_gone_are_dropped_on_load() {
        let fixture = Fixture::new();
        let kept = fixture.worktree("kept");
        let mut store = fixture.store();
        store.save_pane_state(&kept, leaf(json!([shell("t1")])));
        store.save_pane_state("/definitely/not/here", leaf(json!([shell("t2")])));
        store.set_selected_worktree_path("/definitely/not/here");
        store.flush().unwrap();

        let store = fixture.reloaded();
        let state = store.state().unwrap();
        assert_eq!(state.worktrees.keys().collect::<Vec<_>>(), [&kept]);
        assert_eq!(state.selected_worktree_path, None);
    }

    #[test]
    fn inline_scrollback_is_extracted_once() {
        let fixture = Fixture::new();
        let worktree = fixture.worktree("ws");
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
        store.save_pane_state(&worktree, tree);
        store.flush().unwrap();

        let extracted = store.extract_inline_scrollback();
        assert_eq!(extracted.len(), 2);
        assert_eq!(
            extracted["t1"],
            InlineScrollback { scrollback: "one".into(), cwd: Some("/tmp".into()) }
        );
        assert_eq!(extracted["t2"].cwd, None);
        assert!(store.is_dirty());
        assert!(store.extract_inline_scrollback().is_empty());
        assert_eq!(store.terminal_ids().into_iter().collect::<Vec<_>>(), ["t1", "t2"]);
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
        let worktree = fixture.worktree("ws");
        let mut store = fixture.store();
        store.save_pane_state(&worktree, leaf(json!([shell("t1"), shell("t2")])));
        assert!(store.update_unseen_done(&HashSet::from(["t2".to_owned()])));
        assert!(!store.update_unseen_done(&HashSet::from(["t2".to_owned()])));
        store.flush().unwrap();

        let mut store = fixture.reloaded();
        let unseen = |store: &SessionStateStore| -> Vec<bool> {
            store
                .pane_state(&worktree)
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
        let worktree = fixture.worktree("ws");
        let file = json!({
            "version": 1,
            "workspaces": {
                &worktree: {
                    "workspacePath": &worktree,
                    "paneTree": leaf(json!([shell("t1")])),
                    "recentFiles": ["/old/a", "/old/b"],
                    "prState": { "prURL": "https://example.test/pr/1", "bookmarkName": "feature" },
                },
            },
        });
        std::fs::write(fixture.dir.path().join("session-state.json"), file.to_string()).unwrap();

        let mut store = fixture.reloaded();
        assert_eq!(store.recent_files(&worktree), ["/old/a", "/old/b"]);
        assert!(store.is_dirty());
        store.record_recent_file(&worktree, "/old/b");
        store.record_recent_file(&worktree, "");
        assert_eq!(store.recent_files(&worktree), ["/old/b", "/old/a"]);
        for i in 0..60 {
            store.record_recent_file(&worktree, &format!("/f/{i}"));
        }
        assert_eq!(store.recent_files(&worktree).len(), 50);
        assert_eq!(store.recent_files(&worktree)[0], "/f/59");

        // Saving a layout keeps the PR and the recent files.
        store.save_pane_state(&worktree, leaf(json!([shell("t9")])));
        assert_eq!(store.pr_state(&worktree).unwrap().bookmark_name.as_deref(), Some("feature"));
        store.save_pr_state(&worktree, None);
        store.flush().unwrap();
        let store = fixture.reloaded();
        assert_eq!(store.pr_state(&worktree), None);
        assert_eq!(store.recent_files(&worktree).len(), 50);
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
            store.pane_state("/ws").unwrap().tabs()[0].shell_cwd.as_deref(),
            Some("/somewhere")
        );
    }

    #[test]
    fn corrupt_and_newer_files_are_not_loaded() {
        let fixture = Fixture::new();
        let file = fixture.dir.path().join("session-state.json");

        std::fs::write(&file, json!({ "version": 99, "workspaces": {} }).to_string()).unwrap();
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
    fn one_unreadable_worktree_does_not_lose_the_others_or_unknown_keys() {
        let fixture = Fixture::new();
        let worktree = fixture.worktree("ws");
        let file = json!({
            "version": 1,
            "fromANewerBuild": { "keep": "me" },
            "workspaces": {
                &worktree: { "workspacePath": &worktree, "paneTree": leaf(json!([shell("t1")])) },
                "/broken": { "workspacePath": "/broken", "paneTree": { "type": "mystery" } },
            },
        });
        std::fs::write(fixture.dir.path().join("session-state.json"), file.to_string()).unwrap();
        let mut store = fixture.reloaded();
        assert_eq!(store.state().unwrap().worktrees.len(), 1);
        store.set_repo_collapsed("r", true);
        store.flush().unwrap();
        let raw: Value = serde_json::from_slice(
            &std::fs::read(fixture.dir.path().join("session-state.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(raw["fromANewerBuild"], json!({ "keep": "me" }));
    }

    #[test]
    fn windows_persist_migrate_prune_and_stay_compatible() {
        let fixture = Fixture::new();
        let w1 = fixture.worktree("w1");
        let w2 = fixture.worktree("w2");
        let w2_renamed = fixture.worktree("w2-renamed");
        let doomed = fixture.worktree("doomed");
        let mut store = fixture.store();
        store.save_pane_state(&w1, leaf(json!([shell("t-main")])));
        store.save_pane_state(&w2, leaf(json!([shell("t-w2")])));
        store.set_selected_worktree_path(&w1);
        store.save_windows(vec![
            WindowSessionState {
                id: "win-1".to_owned(),
                worktree_path: Some(w1.clone()),
                detached: false,
                pane_tree: None,
                frame: Some(WindowFrameState {
                    x: 100.0,
                    y: 50.0,
                    width: 1400.0,
                    height: 900.0,
                    maximized: false,
                    fullscreen: false,
                }),
                display_uuid: Some("display-a".to_owned()),
                sidebar_visible: Some(true),
                sidebar_width: Some(260.0),
                session_panel_visible: Some(false),
                session_panel_width: Some(320.0),
                extra: BTreeMap::new(),
            },
            WindowSessionState {
                id: "win-2".to_owned(),
                worktree_path: Some(w2.clone()),
                detached: true,
                pane_tree: Some(leaf(json!([shell("t-detached")]))),
                frame: Some(WindowFrameState {
                    x: 1600.0,
                    y: 40.0,
                    width: 1200.0,
                    height: 800.0,
                    maximized: false,
                    fullscreen: false,
                }),
                display_uuid: Some("display-b".to_owned()),
                sidebar_visible: Some(false),
                sidebar_width: None,
                session_panel_visible: None,
                session_panel_width: None,
                extra: BTreeMap::new(),
            },
            WindowSessionState {
                id: "win-doomed-detached".to_owned(),
                worktree_path: Some(doomed.clone()),
                detached: true,
                pane_tree: Some(leaf(json!([shell("t-doomed")]))),
                frame: None,
                display_uuid: None,
                sidebar_visible: None,
                sidebar_width: None,
                session_panel_visible: None,
                session_panel_width: None,
                extra: BTreeMap::new(),
            },
            WindowSessionState {
                id: "win-doomed-primary".to_owned(),
                worktree_path: Some(doomed.clone()),
                detached: false,
                pane_tree: None,
                frame: None,
                display_uuid: None,
                sidebar_visible: None,
                sidebar_width: None,
                session_panel_visible: None,
                session_panel_width: None,
                extra: BTreeMap::new(),
            },
        ]);

        // terminal_ids includes detached window tabs so scrollback/purge keep them alive.
        let ids: Vec<String> = store.terminal_ids().into_iter().collect();
        assert_eq!(ids, ["t-detached", "t-doomed", "t-main", "t-w2"]);

        // update_unseen_done and update_shell_cwds reach detached windows too.
        assert!(store.update_unseen_done(&HashSet::from(["t-detached".to_owned()])));
        store.update_shell_cwds(&HashMap::from([("t-detached".to_owned(), "/tmp/det".to_owned())]));
        store.migrate_worktree_path(&w2, &w2_renamed);
        store.flush().unwrap();

        // Remove the doomed directory before reload: detached window for it drops,
        // primary window keeps its slot with worktree_path cleared.
        std::fs::remove_dir(&doomed).unwrap();
        let reloaded = fixture.reloaded();
        let windows = reloaded.windows();
        assert_eq!(windows.len(), 3);
        assert_eq!(windows[0].id, "win-1");
        assert_eq!(windows[0].display_uuid.as_deref(), Some("display-a"));
        assert_eq!(windows[1].id, "win-2");
        assert_eq!(windows[1].worktree_path.as_deref(), Some(w2_renamed.as_str()));
        let detached_tab = &windows[1].pane_tree.as_ref().unwrap().tabs()[0];
        assert_eq!(detached_tab.unseen_done, Some(true));
        assert_eq!(detached_tab.shell_cwd.as_deref(), Some("/tmp/det"));
        assert_eq!(windows[2].id, "win-doomed-primary");
        assert_eq!(windows[2].worktree_path, None);

        // Version stays 1 and legacy top-level keys stay intact for older builds / tempest2.
        let raw: Value = serde_json::from_slice(
            &std::fs::read(fixture.dir.path().join("session-state.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(raw["version"], 1);
        assert_eq!(raw["selectedWorkspacePath"], w1);
        assert!(raw["workspaces"].is_object());
        assert!(raw["windows"].is_array());
    }

    #[test]
    fn lenient_windows_skips_corrupt_entries_and_forget_drops_detached() {
        let fixture = Fixture::new();
        let w1 = fixture.worktree("w1");
        let file = json!({
            "version": 1,
            "workspaces": {
                &w1: { "workspacePath": &w1, "paneTree": leaf(json!([shell("t1")])) },
            },
            "windows": [
                { "id": "ok", "workspacePath": &w1, "detached": true, "paneTree": leaf(json!([shell("t2")])) },
                { "notAnId": 42 },
            ],
        });
        std::fs::write(fixture.dir.path().join("session-state.json"), file.to_string()).unwrap();
        let mut store = fixture.reloaded();
        assert_eq!(store.windows().len(), 1);
        assert_eq!(store.windows()[0].id, "ok");

        store.forget_worktree(&w1);
        assert!(store.windows().is_empty());
    }

    #[test]
    fn non_array_windows_does_not_corrupt_session_and_unknown_window_fields_survive() {
        let fixture = Fixture::new();
        let w1 = fixture.worktree("w1");

        // 1. A legacy/foreign non-array value under `windows` must not fail load.
        let file = json!({
            "version": 1,
            "selectedWorkspacePath": &w1,
            "workspaces": {
                &w1: { "workspacePath": &w1, "paneTree": leaf(json!([shell("t1")])) },
            },
            "windows": { "legacy": true },
        });
        std::fs::write(fixture.dir.path().join("session-state.json"), file.to_string()).unwrap();
        let store = fixture.reloaded();
        assert!(store.pane_state(&w1).is_some(), "workspaces must still load");
        assert!(store.windows().is_empty());
        assert!(
            !fixture.dir.path().join("session-state.json.corrupt").exists(),
            "session file must not be renamed corrupt"
        );

        // 2. Unknown fields inside a WindowSessionState object survive save/reload.
        let file2 = json!({
            "version": 1,
            "workspaces": {
                &w1: { "workspacePath": &w1, "paneTree": leaf(json!([shell("t1")])) },
            },
            "windows": [
                { "id": "w-ext", "workspacePath": &w1, "futureWindowField": "keep-me" },
            ],
        });
        std::fs::write(fixture.dir.path().join("session-state.json"), file2.to_string()).unwrap();
        let mut store2 = fixture.reloaded();
        let saved = store2.windows().to_vec();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].extra.get("futureWindowField"), Some(&json!("keep-me")));
        store2.save_windows(saved);
        store2.flush().unwrap();
        let raw: Value = serde_json::from_slice(
            &std::fs::read(fixture.dir.path().join("session-state.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(raw["windows"][0]["futureWindowField"], "keep-me");
    }

    #[test]
    fn worktree_order_round_trips_migrates_forgets_and_loads_leniently() {
        let fixture = Fixture::new();
        let repo = fixture.worktree("repo");
        let w1 = fixture.worktree("w1");
        let w2 = fixture.worktree("w2");
        let w2_renamed = fixture.worktree("w2-renamed");

        let mut store = fixture.store();
        store.set_worktree_order(&repo, vec![w2.clone(), w1.clone(), w2.clone()]);
        assert_eq!(store.worktree_order(&repo), &[w2.clone(), w1.clone()]);
        store.flush().unwrap();

        let mut reloaded = fixture.reloaded();
        assert_eq!(reloaded.worktree_order(&repo), &[w2.clone(), w1.clone()]);

        // Rename keeps the worktree at its manual slot, even when a stale
        // destination path appears earlier in the saved list.
        reloaded.set_worktree_order(&repo, vec![w2_renamed.clone(), w1.clone(), w2.clone()]);
        reloaded.migrate_worktree_path(&w2, &w2_renamed);
        assert_eq!(reloaded.worktree_order(&repo), &[w1.clone(), w2_renamed.clone()]);

        // remove_worktree_from_order removes only the ordering entry.
        assert!(reloaded.remove_worktree_from_order(&w2_renamed));
        assert_eq!(reloaded.worktree_order(&repo), std::slice::from_ref(&w1));
        assert!(!reloaded.remove_worktree_from_order(&w2_renamed));
        reloaded.set_worktree_order(&repo, vec![w2_renamed.clone(), w1.clone()]);

        // Filtering drops unknown worktrees.
        let filtered = reloaded.state().unwrap().filtered_for_known_worktrees([w1.as_str()]);
        assert_eq!(
            filtered.worktree_order_by_repo.as_ref().and_then(|m| m.get(&repo)),
            Some(&vec![w1.clone()])
        );

        // Forget removes a single worktree (including its hidden state); forget_repo clears the whole repo.
        reloaded.set_worktree_hidden(&w2_renamed, true);
        assert!(
            reloaded
                .state()
                .and_then(|s| s.hidden_worktree_paths.as_ref())
                .is_some_and(|h| h.contains(&w2_renamed))
        );
        reloaded.forget_worktree(&w2_renamed);
        assert_eq!(reloaded.worktree_order(&repo), std::slice::from_ref(&w1));
        assert!(
            !reloaded
                .state()
                .and_then(|s| s.hidden_worktree_paths.as_ref())
                .is_some_and(|h| h.contains(&w2_renamed))
        );
        reloaded.forget_repo_worktree_order(&repo);
        assert!(reloaded.worktree_order(&repo).is_empty());

        // Missing worktree directories are dropped on reload.
        reloaded.set_worktree_order(&repo, vec![w1.clone(), "/nonexistent/wt".into()]);
        reloaded.flush().unwrap();
        let reloaded = fixture.reloaded();
        assert_eq!(reloaded.worktree_order(&repo), std::slice::from_ref(&w1));

        // Malformed worktreeOrderByRepo never corrupts the rest of session-state.json.
        let bad = json!({
            "version": 1,
            "workspaces": {
                &w1: { "workspacePath": &w1, "paneTree": leaf(json!([shell("t1")])) },
            },
            "worktreeOrderByRepo": "not-an-object",
        });
        std::fs::write(fixture.dir.path().join("session-state.json"), bad.to_string()).unwrap();
        let recovered = fixture.reloaded();
        assert!(recovered.pane_state(&w1).is_some());
        assert!(recovered.worktree_order(&repo).is_empty());
    }
}
