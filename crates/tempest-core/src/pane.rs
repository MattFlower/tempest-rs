//! The pane layout of a workspace: a tree of splits whose leaves are panes,
//! each holding tabs. Trees are values; every operation returns a new tree.
//!
//! [`PaneNodeState`] is the form saved in `session-state.json`. It keeps
//! tempest2's field names (and the Swift-era spellings tempest2 still reads).

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::types::PaneTabKind;

fn new_id() -> String {
    Uuid::new_v4().to_string()
}

/// How an editor tab shows its file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EditorType {
    /// A terminal editor running in a PTY.
    #[serde(rename = "neovim")]
    Neovim,
    /// The built-in editor. Saved as "monaco", the name tempest2 gave it.
    #[serde(rename = "monaco")]
    BuiltIn,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DiffScope {
    CurrentChange,
    SinceTrunk,
    SingleCommit,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PaneTab {
    pub id: String,
    pub kind: PaneTabKind,
    pub label: String,
    /// The PTY this tab shows, for terminal-backed kinds.
    pub terminal_id: Option<String>,
    pub browser_url: Option<String>,
    /// Claude: session UUID. Pi: path to the `.jsonl` session file.
    pub session_id: Option<String>,
    pub is_alive: bool,
    pub markdown_file_path: Option<String>,
    pub editor_file_path: Option<String>,
    pub editor_line_number: Option<u32>,
    pub editor_type: Option<EditorType>,
    pub image_file_path: Option<String>,
    pub diff_scope: Option<DiffScope>,
    /// Shell working directory, tracked through OSC 7.
    pub shell_cwd: Option<String>,
    /// "Done, not yet seen" marker for agent tabs, kept across restarts.
    pub unseen_done: bool,
    /// Transient: continue the agent's most recent session.
    pub resume: bool,
    /// Transient: saved scrollback to repaint on startup.
    pub scrollback_content: Option<String>,
    /// Transient: the PTY was already started by the backend; attach to it.
    pub prestarted: bool,
    /// Transient: the terminal survived the last quit; attach, and only
    /// start a new one if that fails.
    pub reattach: bool,
}

impl PaneTab {
    pub fn new(kind: PaneTabKind, label: impl Into<String>) -> Self {
        Self {
            id: new_id(),
            kind,
            label: label.into(),
            terminal_id: None,
            browser_url: None,
            session_id: None,
            is_alive: true,
            markdown_file_path: None,
            editor_file_path: None,
            editor_line_number: None,
            editor_type: None,
            image_file_path: None,
            diff_scope: None,
            shell_cwd: None,
            unseen_done: false,
            resume: false,
            scrollback_content: None,
            prestarted: false,
            reattach: false,
        }
    }

    /// Whether this tab is backed by a PTY.
    pub fn needs_terminal(&self) -> bool {
        self.kind.is_agent()
            || self.kind == PaneTabKind::Shell
            || (self.kind == PaneTabKind::Editor && self.editor_type != Some(EditorType::BuiltIn))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Pane {
    pub id: String,
    pub tabs: Vec<PaneTab>,
    pub selected_tab_id: Option<String>,
}

impl Pane {
    pub fn new(tab: Option<PaneTab>) -> Self {
        let selected_tab_id = tab.as_ref().map(|tab| tab.id.clone());
        Self {
            id: new_id(),
            tabs: tab.into_iter().collect(),
            selected_tab_id,
        }
    }

    pub fn selected_tab(&self) -> Option<&PaneTab> {
        let id = self.selected_tab_id.as_deref()?;
        self.tabs.iter().find(|tab| tab.id == id)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum PaneNode {
    Leaf(Pane),
    Split {
        id: String,
        children: Vec<PaneNode>,
        ratios: Vec<f64>,
    },
}

/// The narrowest a pane can be dragged, as a share of its split.
pub const MIN_RATIO: f64 = 0.05;

fn even_ratios(count: usize) -> Vec<f64> {
    vec![1. / count as f64; count]
}

impl PaneNode {
    /// A split with the given ratios, or even ones.
    pub fn split(children: Vec<PaneNode>, ratios: Option<Vec<f64>>) -> PaneNode {
        let ratios = ratios.unwrap_or_else(|| even_ratios(children.len()));
        PaneNode::Split {
            id: new_id(),
            children,
            ratios,
        }
    }

    pub fn all_panes(&self) -> Vec<&Pane> {
        match self {
            PaneNode::Leaf(pane) => vec![pane],
            PaneNode::Split { children, .. } => {
                children.iter().flat_map(PaneNode::all_panes).collect()
            }
        }
    }

    pub fn find_pane(&self, pane_id: &str) -> Option<&Pane> {
        self.all_panes().into_iter().find(|pane| pane.id == pane_id)
    }

    pub fn find_pane_by_tab_id(&self, tab_id: &str) -> Option<&Pane> {
        self.all_panes()
            .into_iter()
            .find(|pane| pane.tabs.iter().any(|tab| tab.id == tab_id))
    }

    /// Insert `new_pane` next to the pane `anchor_id`: as a sibling if the
    /// anchor is already in a split (which is then evened out), otherwise by
    /// splitting the anchor in two.
    fn inserting(&self, new_pane: &Pane, anchor_id: &str, after: bool) -> PaneNode {
        let leaf = || PaneNode::Leaf(new_pane.clone());
        match self {
            PaneNode::Leaf(pane) if pane.id == anchor_id => {
                let children = if after {
                    vec![self.clone(), leaf()]
                } else {
                    vec![leaf(), self.clone()]
                };
                PaneNode::Split {
                    id: new_id(),
                    children,
                    ratios: vec![0.5, 0.5],
                }
            }
            PaneNode::Leaf(_) => self.clone(),
            PaneNode::Split {
                id,
                children,
                ratios,
            } => {
                let direct = children
                    .iter()
                    .position(|child| matches!(child, PaneNode::Leaf(p) if p.id == anchor_id));
                match direct {
                    Some(index) => {
                        let mut children = children.clone();
                        children.insert(index + after as usize, leaf());
                        let ratios = even_ratios(children.len());
                        PaneNode::Split {
                            id: id.clone(),
                            children,
                            ratios,
                        }
                    }
                    None => PaneNode::Split {
                        id: id.clone(),
                        children: children
                            .iter()
                            .map(|child| child.inserting(new_pane, anchor_id, after))
                            .collect(),
                        ratios: ratios.clone(),
                    },
                }
            }
        }
    }

    pub fn adding_pane(&self, new_pane: &Pane, after_pane_id: &str) -> PaneNode {
        self.inserting(new_pane, after_pane_id, true)
    }

    pub fn adding_pane_before(&self, new_pane: &Pane, before_pane_id: &str) -> PaneNode {
        self.inserting(new_pane, before_pane_id, false)
    }

    /// Remove a pane. A split left with one child collapses into it; `None`
    /// means nothing is left.
    pub fn removing_pane(&self, pane_id: &str) -> Option<PaneNode> {
        match self {
            PaneNode::Leaf(pane) => (pane.id != pane_id).then(|| self.clone()),
            PaneNode::Split {
                id,
                children,
                ratios,
            } => {
                let mut remaining: Vec<PaneNode> = children
                    .iter()
                    .filter_map(|child| child.removing_pane(pane_id))
                    .collect();
                match remaining.len() {
                    0 => None,
                    1 => remaining.pop(),
                    count => {
                        // Keep the user's ratios when the removal was deeper down.
                        let ratios = if count == children.len() {
                            ratios.clone()
                        } else {
                            even_ratios(count)
                        };
                        Some(PaneNode::Split {
                            id: id.clone(),
                            children: remaining,
                            ratios,
                        })
                    }
                }
            }
        }
    }

    pub fn updating_pane(&self, pane_id: &str, transform: &dyn Fn(&Pane) -> Pane) -> PaneNode {
        match self {
            PaneNode::Leaf(pane) if pane.id == pane_id => PaneNode::Leaf(transform(pane)),
            PaneNode::Leaf(_) => self.clone(),
            PaneNode::Split {
                id,
                children,
                ratios,
            } => PaneNode::Split {
                id: id.clone(),
                children: children
                    .iter()
                    .map(|child| child.updating_pane(pane_id, transform))
                    .collect(),
                ratios: ratios.clone(),
            },
        }
    }

    /// Move a tab within its pane or to another pane, selecting it there.
    /// A source pane left empty is removed.
    pub fn moving_tab(
        &self,
        tab_id: &str,
        from_pane_id: &str,
        to_pane_id: &str,
        at_index: Option<usize>,
    ) -> PaneNode {
        let Some(source) = self.find_pane(from_pane_id) else {
            return self.clone();
        };
        let Some(tab) = source.tabs.iter().find(|tab| tab.id == tab_id).cloned() else {
            return self.clone();
        };
        let source_tab_count = source.tabs.len();

        let insert = |pane: &Pane, tabs: Vec<PaneTab>| {
            let mut tabs = tabs;
            let index = at_index.unwrap_or(tabs.len()).min(tabs.len());
            tabs.insert(index, tab.clone());
            Pane {
                id: pane.id.clone(),
                tabs,
                selected_tab_id: Some(tab.id.clone()),
            }
        };

        if from_pane_id == to_pane_id {
            return self.updating_pane(from_pane_id, &|pane| {
                insert(
                    pane,
                    pane.tabs
                        .iter()
                        .filter(|t| t.id != tab_id)
                        .cloned()
                        .collect(),
                )
            });
        }
        if self.find_pane(to_pane_id).is_none() {
            return self.clone();
        }

        let added = self.updating_pane(to_pane_id, &|pane| insert(pane, pane.tabs.clone()));
        if source_tab_count <= 1 {
            return added.removing_pane(from_pane_id).unwrap_or(added);
        }
        added.updating_pane(from_pane_id, &|pane| {
            let tabs: Vec<PaneTab> = pane
                .tabs
                .iter()
                .filter(|t| t.id != tab_id)
                .cloned()
                .collect();
            let selected_tab_id = if pane.selected_tab_id.as_deref() == Some(tab_id) {
                tabs.last().map(|tab| tab.id.clone())
            } else {
                pane.selected_tab_id.clone()
            };
            Pane {
                id: pane.id.clone(),
                tabs,
                selected_tab_id,
            }
        })
    }

    /// The ratios of a split anywhere in the tree.
    pub fn split_ratios(&self, split_id: &str) -> Option<&[f64]> {
        match self {
            PaneNode::Leaf(_) => None,
            PaneNode::Split { id, ratios, .. } if id == split_id => Some(ratios),
            PaneNode::Split { children, .. } => children
                .iter()
                .find_map(|child| child.split_ratios(split_id)),
        }
    }

    /// Move the divider after child `index` of a split by `delta` (a share of
    /// the split's width), keeping both neighbours at least [`MIN_RATIO`] wide.
    pub fn dragging_divider(&self, split_id: &str, index: usize, delta: f64) -> PaneNode {
        let Some(ratios) = self.split_ratios(split_id) else {
            return self.clone();
        };
        if index + 1 >= ratios.len() {
            return self.clone();
        }
        let mut ratios = ratios.to_vec();
        let mut left = ratios[index] + delta;
        let mut right = ratios[index + 1] - delta;
        if left < MIN_RATIO {
            right -= MIN_RATIO - left;
            left = MIN_RATIO;
        }
        if right < MIN_RATIO {
            left -= MIN_RATIO - right;
            right = MIN_RATIO;
        }
        ratios[index] = left;
        ratios[index + 1] = right;
        self.with_ratios(split_id, &ratios)
    }

    /// Give the children of the top-level split equal widths.
    pub fn resetting_ratios(&self) -> PaneNode {
        match self {
            PaneNode::Split { id, children, .. } => {
                self.with_ratios(id, &even_ratios(children.len()))
            }
            PaneNode::Leaf(_) => self.clone(),
        }
    }

    pub fn with_ratios(&self, split_id: &str, new_ratios: &[f64]) -> PaneNode {
        match self {
            PaneNode::Leaf(_) => self.clone(),
            PaneNode::Split {
                id,
                children,
                ratios,
            } => PaneNode::Split {
                id: id.clone(),
                children: children
                    .iter()
                    .map(|child| child.with_ratios(split_id, new_ratios))
                    .collect(),
                ratios: if id == split_id {
                    new_ratios.to_vec()
                } else {
                    ratios.clone()
                },
            },
        }
    }
}

// --- Defaults for a new workspace ---

/// A pane kind offered as the first tab of a new workspace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DefaultPaneOption {
    pub kind: PaneTabKind,
    pub label: &'static str,
    pub description: &'static str,
    pub tab_label: &'static str,
}

pub const DEFAULT_PANE_OPTIONS: [DefaultPaneOption; 9] = {
    const fn option(
        kind: PaneTabKind,
        label: &'static str,
        description: &'static str,
        tab_label: &'static str,
    ) -> DefaultPaneOption {
        DefaultPaneOption {
            kind,
            label,
            description,
            tab_label,
        }
    }
    [
        option(
            PaneTabKind::Claude,
            "Claude",
            "Start Claude Code in the workspace.",
            "Claude",
        ),
        option(PaneTabKind::Pi, "Pi", "Start Pi in the workspace.", "Pi"),
        option(
            PaneTabKind::Codex,
            "Codex",
            "Start Codex in the workspace.",
            "Codex",
        ),
        option(
            PaneTabKind::Antigravity,
            "Antigravity",
            "Start Antigravity (agy) in the workspace.",
            "Antigravity",
        ),
        option(
            PaneTabKind::Shell,
            "Terminal",
            "Start a regular shell terminal.",
            "Shell",
        ),
        option(
            PaneTabKind::Browser,
            "Browser",
            "Open a browser pane.",
            "Browser",
        ),
        option(
            PaneTabKind::HistoryViewer,
            "Chat History",
            "Open the agent history viewer.",
            "History",
        ),
        option(
            PaneTabKind::PrDashboard,
            "Code Review",
            "Open the pull request code review view.",
            "Code Review",
        ),
        option(
            PaneTabKind::KeymapHelp,
            "Keymap",
            "Open the keymap reference.",
            "Keymap",
        ),
    ]
};

/// The option for `kind`, or the first option (Claude) if `kind` is not offered.
pub fn default_pane_option(kind: Option<PaneTabKind>) -> DefaultPaneOption {
    DEFAULT_PANE_OPTIONS
        .into_iter()
        .find(|option| Some(option.kind) == kind)
        .unwrap_or(DEFAULT_PANE_OPTIONS[0])
}

pub fn default_workspace_tab(kind: Option<PaneTabKind>) -> PaneTab {
    let option = default_pane_option(kind);
    let mut tab = PaneTab::new(option.kind, option.tab_label);
    if tab.needs_terminal() {
        tab.terminal_id = Some(new_id());
    }
    if option.kind == PaneTabKind::Browser {
        tab.browser_url = Some("https://google.com".to_owned());
    }
    tab
}

/// A one-pane tree for a new workspace.
pub fn default_workspace_pane_tree(kind: Option<PaneTabKind>) -> PaneNode {
    PaneNode::Leaf(Pane::new(Some(default_workspace_tab(kind))))
}

// --- Persistence ---

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkdownViewerState {
    pub file_path: String,
}

/// One saved tab. `kind` stays a string so a kind this version does not know
/// survives a load and save by another version; such tabs are skipped when
/// the tree is brought to life.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaneTabState {
    pub kind: String,
    #[serde(default)]
    pub label: String,
    /// Written as `sessionID`, the Swift-era spelling; `sessionId` is read too.
    #[serde(
        default,
        rename = "sessionID",
        alias = "sessionId",
        skip_serializing_if = "Option::is_none"
    )]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_id: Option<String>,
    #[serde(
        default,
        rename = "browserURL",
        alias = "browserUrl",
        skip_serializing_if = "Option::is_none"
    )]
    pub browser_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub markdown_file_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub markdown_viewer_state: Option<MarkdownViewerState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editor_file_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editor_line_number: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editor_type: Option<EditorType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_file_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_scope: Option<DiffScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell_cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scrollback_content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unseen_done: Option<bool>,
    /// Set on load, never saved: the tab's terminal is still running.
    #[serde(default, skip_serializing)]
    pub live: Option<bool>,
}

/// Read tabs one by one so a single unreadable tab does not lose the pane.
fn lenient_tabs<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<PaneTabState>, D::Error> {
    let raw = Vec::<Value>::deserialize(deserializer)?;
    Ok(raw
        .into_iter()
        .filter_map(|tab| serde_json::from_value(tab).ok())
        .collect())
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaneState {
    #[serde(deserialize_with = "lenient_tabs")]
    pub tabs: Vec<PaneTabState>,
    #[serde(default)]
    pub selected_tab_index: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum PaneNodeState {
    Leaf {
        pane: PaneState,
    },
    Split {
        children: Vec<PaneNodeState>,
        ratios: Vec<f64>,
    },
}

impl PaneNodeState {
    /// Every saved tab in the tree, in order.
    pub fn tabs(&self) -> Vec<&PaneTabState> {
        match self {
            PaneNodeState::Leaf { pane } => pane.tabs.iter().collect(),
            PaneNodeState::Split { children, .. } => {
                children.iter().flat_map(PaneNodeState::tabs).collect()
            }
        }
    }

    /// Apply `update` to every saved tab in the tree.
    pub fn for_each_tab_mut(&mut self, update: &mut dyn FnMut(&mut PaneTabState)) {
        match self {
            PaneNodeState::Leaf { pane } => pane.tabs.iter_mut().for_each(update),
            PaneNodeState::Split { children, .. } => children
                .iter_mut()
                .for_each(|child| child.for_each_tab_mut(update)),
        }
    }
}

fn kind_from_saved(kind: &str) -> Option<PaneTabKind> {
    serde_json::from_value(Value::String(kind.to_owned())).ok()
}

fn kind_to_saved(kind: PaneTabKind) -> String {
    match serde_json::to_value(kind) {
        Ok(Value::String(kind)) => kind,
        _ => unreachable!("pane tab kinds serialize as strings"),
    }
}

impl PaneNode {
    /// The form written to `session-state.json`.
    pub fn to_state(&self) -> PaneNodeState {
        match self {
            PaneNode::Leaf(pane) => {
                let tabs = pane
                    .tabs
                    .iter()
                    .map(|tab| PaneTabState {
                        kind: kind_to_saved(tab.kind),
                        label: tab.label.clone(),
                        session_id: tab.session_id.clone(),
                        terminal_id: tab.terminal_id.clone(),
                        browser_url: tab.browser_url.clone(),
                        markdown_file_path: tab.markdown_file_path.clone(),
                        markdown_viewer_state: tab
                            .markdown_file_path
                            .clone()
                            .map(|file_path| MarkdownViewerState { file_path }),
                        editor_file_path: tab.editor_file_path.clone(),
                        editor_line_number: tab.editor_line_number,
                        editor_type: tab.editor_type,
                        image_file_path: tab.image_file_path.clone(),
                        diff_scope: tab.diff_scope,
                        shell_cwd: tab.shell_cwd.clone(),
                        scrollback_content: None,
                        unseen_done: tab.unseen_done.then_some(true),
                        live: None,
                    })
                    .collect();
                let selected_tab_index = pane
                    .tabs
                    .iter()
                    .position(|tab| Some(&tab.id) == pane.selected_tab_id.as_ref())
                    .unwrap_or(0);
                PaneNodeState::Leaf {
                    pane: PaneState {
                        tabs,
                        selected_tab_index,
                    },
                }
            }
            PaneNode::Split {
                children, ratios, ..
            } => PaneNodeState::Split {
                children: children.iter().map(PaneNode::to_state).collect(),
                ratios: ratios.clone(),
            },
        }
    }

    /// Bring a saved tree to life with fresh ids. Terminal-backed tabs get a
    /// new terminal id unless their terminal is still running (`live`).
    pub fn from_state(state: &PaneNodeState) -> PaneNode {
        match state {
            PaneNodeState::Leaf { pane } => {
                let tabs: Vec<PaneTab> = pane
                    .tabs
                    .iter()
                    .filter_map(|saved| {
                        let mut tab =
                            PaneTab::new(kind_from_saved(&saved.kind)?, saved.label.clone());
                        tab.session_id = saved.session_id.clone();
                        tab.browser_url = saved.browser_url.clone();
                        tab.markdown_file_path = saved.markdown_file_path.clone().or_else(|| {
                            saved
                                .markdown_viewer_state
                                .as_ref()
                                .map(|state| state.file_path.clone())
                        });
                        tab.editor_file_path = saved.editor_file_path.clone();
                        tab.editor_line_number = saved.editor_line_number;
                        tab.editor_type = saved.editor_type;
                        tab.image_file_path = saved.image_file_path.clone();
                        tab.diff_scope = saved.diff_scope;
                        tab.shell_cwd = saved.shell_cwd.clone();
                        tab.scrollback_content = saved.scrollback_content.clone();
                        tab.unseen_done = saved.unseen_done == Some(true);
                        if tab.needs_terminal() {
                            let live = saved.live == Some(true) && saved.terminal_id.is_some();
                            tab.reattach = live;
                            tab.terminal_id = if live {
                                saved.terminal_id.clone()
                            } else {
                                Some(new_id())
                            };
                        }
                        Some(tab)
                    })
                    .collect();
                let selected_tab_id = tabs
                    .get(pane.selected_tab_index)
                    .or_else(|| tabs.first())
                    .map(|tab| tab.id.clone());
                PaneNode::Leaf(Pane {
                    id: new_id(),
                    tabs,
                    selected_tab_id,
                })
            }
            PaneNodeState::Split { children, ratios } => PaneNode::Split {
                id: new_id(),
                children: children.iter().map(PaneNode::from_state).collect(),
                ratios: ratios.clone(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pane(labels: &[&str]) -> Pane {
        let tabs: Vec<PaneTab> = labels
            .iter()
            .map(|label| PaneTab::new(PaneTabKind::Shell, *label))
            .collect();
        let selected_tab_id = tabs.first().map(|tab| tab.id.clone());
        Pane {
            id: new_id(),
            tabs,
            selected_tab_id,
        }
    }

    fn labels(pane: &Pane) -> Vec<&str> {
        pane.tabs.iter().map(|tab| tab.label.as_str()).collect()
    }

    fn pane_order(node: &PaneNode) -> Vec<&str> {
        node.all_panes()
            .into_iter()
            .map(|pane| pane.tabs[0].label.as_str())
            .collect()
    }

    fn leaf_state(tabs: Value) -> PaneNodeState {
        serde_json::from_value(
            json!({ "type": "leaf", "pane": { "tabs": tabs, "selectedTabIndex": 0 } }),
        )
        .unwrap()
    }

    fn tabs_of(node: &PaneNode) -> &[PaneTab] {
        match node {
            PaneNode::Leaf(pane) => &pane.tabs,
            PaneNode::Split { .. } => panic!("expected a leaf"),
        }
    }

    #[test]
    fn a_tab_whose_terminal_is_still_running_keeps_its_id_and_reattaches() {
        let node = PaneNode::from_state(&leaf_state(json!([
            { "kind": "claude", "label": "Claude", "terminalId": "term-live", "sessionID": "s1", "live": true }
        ])));
        let tab = &tabs_of(&node)[0];
        assert_eq!(tab.terminal_id.as_deref(), Some("term-live"));
        assert!(tab.reattach);
        assert_eq!(tab.session_id.as_deref(), Some("s1"));
    }

    #[test]
    fn a_tab_whose_terminal_is_gone_gets_a_fresh_id() {
        let node = PaneNode::from_state(&leaf_state(json!([
            { "kind": "shell", "label": "Shell", "terminalId": "term-dead" }
        ])));
        let tab = &tabs_of(&node)[0];
        assert!(tab.terminal_id.is_some());
        assert_ne!(tab.terminal_id.as_deref(), Some("term-dead"));
        assert!(!tab.reattach);
    }

    #[test]
    fn the_live_flag_needs_a_terminal_id_and_is_never_written_back() {
        let node = PaneNode::from_state(&leaf_state(json!([
            { "kind": "codex", "label": "Codex", "live": true },
            { "kind": "shell", "label": "Shell", "terminalId": "term-live", "live": true },
        ])));
        let codex = &tabs_of(&node)[0];
        assert!(!codex.reattach);
        assert!(codex.terminal_id.is_some());

        let saved = serde_json::to_value(node.to_state()).unwrap();
        let shell = &saved["pane"]["tabs"][1];
        assert_eq!(shell["terminalId"], "term-live");
        assert!(shell.get("live").is_none());
        assert!(shell.get("reattach").is_none());
    }

    #[test]
    fn older_spellings_are_read_and_unknown_or_broken_tabs_are_skipped() {
        let state = leaf_state(json!([
            { "kind": "diffViewer", "label": "Removed in 0.13" },
            { "kind": "markdownViewer", "label": "Notes", "markdownViewerState": { "filePath": "/n.md" } },
            { "kind": "browser", "label": "Web", "browserUrl": "https://a.test", "sessionId": "lower" },
            { "label": "no kind" },
            { "kind": "editor", "label": "main.rs", "editorType": "monaco", "editorFilePath": "/main.rs" },
            { "kind": "editor", "label": "nvim", "editorType": "neovim" },
        ]));
        let node = PaneNode::from_state(&state);
        let tabs = tabs_of(&node);
        assert_eq!(
            tabs.iter().map(|t| t.label.as_str()).collect::<Vec<_>>(),
            ["Notes", "Web", "main.rs", "nvim"]
        );
        assert_eq!(tabs[0].markdown_file_path.as_deref(), Some("/n.md"));
        assert_eq!(tabs[1].browser_url.as_deref(), Some("https://a.test"));
        assert_eq!(tabs[1].session_id.as_deref(), Some("lower"));
        assert_eq!(tabs[1].terminal_id, None);
        assert_eq!(tabs[2].terminal_id, None, "the built-in editor has no PTY");
        assert!(tabs[3].terminal_id.is_some(), "a terminal editor does");

        let saved = serde_json::to_value(node.to_state()).unwrap();
        assert_eq!(
            saved["pane"]["tabs"][0]["markdownViewerState"]["filePath"],
            "/n.md"
        );
        assert_eq!(saved["pane"]["tabs"][1]["sessionID"], "lower");
        assert_eq!(saved["pane"]["tabs"][1]["browserURL"], "https://a.test");
        assert_eq!(saved["pane"]["tabs"][2]["editorType"], "monaco");
    }

    #[test]
    fn selection_survives_a_round_trip() {
        let mut first = pane(&["a", "b", "c"]);
        first.selected_tab_id = Some(first.tabs[2].id.clone());
        let tree = PaneNode::split(
            vec![PaneNode::Leaf(first), PaneNode::Leaf(pane(&["d"]))],
            Some(vec![0.3, 0.7]),
        );
        let state = tree.to_state();
        let restored = PaneNode::from_state(
            &serde_json::from_value(serde_json::to_value(&state).unwrap()).unwrap(),
        );
        let panes = restored.all_panes();
        assert_eq!(panes[0].selected_tab().unwrap().label, "c");
        assert!(matches!(&restored, PaneNode::Split { ratios, .. } if ratios == &[0.3, 0.7]));
        assert_eq!(restored.to_state(), {
            let mut expected = state;
            // Fresh terminal ids are assigned on restore.
            let mut ids = restored
                .all_panes()
                .into_iter()
                .flat_map(|p| p.tabs.iter())
                .map(|t| t.terminal_id.clone());
            expected.for_each_tab_mut(&mut |tab| tab.terminal_id = ids.next().unwrap());
            expected
        });
    }

    #[test]
    fn adding_a_pane_splits_a_leaf_and_joins_an_existing_split() {
        let (a, b, c) = (pane(&["a"]), pane(&["b"]), pane(&["c"]));
        let root = PaneNode::Leaf(a.clone());
        let two = root.adding_pane(&b, &a.id);
        assert_eq!(pane_order(&two), ["a", "b"]);
        assert!(matches!(&two, PaneNode::Split { ratios, .. } if ratios == &[0.5, 0.5]));

        let three = two.adding_pane(&c, &a.id);
        assert_eq!(pane_order(&three), ["a", "c", "b"]);
        let PaneNode::Split {
            children, ratios, ..
        } = &three
        else {
            panic!()
        };
        assert_eq!(children.len(), 3, "a sibling, not a nested split");
        assert!(ratios.iter().all(|ratio| (ratio - 1. / 3.).abs() < 1e-9));

        assert_eq!(
            pane_order(&two.adding_pane_before(&c, &a.id)),
            ["c", "a", "b"]
        );
        assert_eq!(root.adding_pane(&b, "missing"), root);
    }

    #[test]
    fn removing_a_pane_collapses_single_child_splits() {
        let (a, b, c) = (pane(&["a"]), pane(&["b"]), pane(&["c"]));
        let inner = PaneNode::split(
            vec![PaneNode::Leaf(b.clone()), PaneNode::Leaf(c.clone())],
            None,
        );
        let root = PaneNode::split(vec![PaneNode::Leaf(a.clone()), inner], Some(vec![0.2, 0.8]));

        let without_c = root.removing_pane(&c.id).unwrap();
        assert_eq!(pane_order(&without_c), ["a", "b"]);
        let PaneNode::Split {
            children, ratios, ..
        } = &without_c
        else {
            panic!()
        };
        assert!(
            children
                .iter()
                .all(|child| matches!(child, PaneNode::Leaf(_)))
        );
        assert_eq!(ratios, &[0.2, 0.8], "the outer split kept its ratios");

        let only_inner = root.removing_pane(&a.id).unwrap();
        assert_eq!(pane_order(&only_inner), ["b", "c"]);
        assert_eq!(PaneNode::Leaf(a.clone()).removing_pane(&a.id), None);
    }

    #[test]
    fn moving_a_tab_between_panes_selects_it_and_removes_an_emptied_pane() {
        let (a, b) = (pane(&["a1", "a2"]), pane(&["b1"]));
        let root = PaneNode::split(
            vec![PaneNode::Leaf(a.clone()), PaneNode::Leaf(b.clone())],
            None,
        );

        let moved = root.moving_tab(&a.tabs[0].id, &a.id, &b.id, Some(0));
        let to = moved.find_pane(&b.id).unwrap();
        assert_eq!(labels(to), ["a1", "b1"]);
        assert_eq!(to.selected_tab().unwrap().label, "a1");
        let from = moved.find_pane(&a.id).unwrap();
        assert_eq!(labels(from), ["a2"]);
        assert_eq!(
            from.selected_tab().unwrap().label,
            "a2",
            "selection moved off the departed tab"
        );

        let emptied = root.moving_tab(&b.tabs[0].id, &b.id, &a.id, None);
        assert!(matches!(&emptied, PaneNode::Leaf(p) if labels(p) == ["a1", "a2", "b1"]));

        assert_eq!(root.moving_tab("missing", &a.id, &b.id, None), root);
        assert_eq!(root.moving_tab(&a.tabs[0].id, &a.id, "missing", None), root);
    }

    #[test]
    fn reordering_within_a_pane() {
        let a = pane(&["one", "two", "three"]);
        let root = PaneNode::Leaf(a.clone());
        let last = root.moving_tab(&a.tabs[0].id, &a.id, &a.id, None);
        assert_eq!(
            labels(last.find_pane(&a.id).unwrap()),
            ["two", "three", "one"]
        );
        let middle = root.moving_tab(&a.tabs[2].id, &a.id, &a.id, Some(1));
        assert_eq!(
            labels(middle.find_pane(&a.id).unwrap()),
            ["one", "three", "two"]
        );
        let clamped = root.moving_tab(&a.tabs[0].id, &a.id, &a.id, Some(99));
        assert_eq!(
            labels(clamped.find_pane(&a.id).unwrap()),
            ["two", "three", "one"]
        );
    }

    #[test]
    fn ratios_are_set_on_the_named_split_only() {
        let inner = PaneNode::split(
            vec![PaneNode::Leaf(pane(&["b"])), PaneNode::Leaf(pane(&["c"]))],
            None,
        );
        let PaneNode::Split { id: inner_id, .. } = &inner else {
            panic!()
        };
        let inner_id = inner_id.clone();
        let root = PaneNode::split(vec![PaneNode::Leaf(pane(&["a"])), inner], None);
        let PaneNode::Split {
            children, ratios, ..
        } = root.with_ratios(&inner_id, &[0.9, 0.1])
        else {
            panic!()
        };
        assert_eq!(ratios, [0.5, 0.5]);
        assert!(matches!(&children[1], PaneNode::Split { ratios, .. } if ratios == &[0.9, 0.1]));
    }

    #[test]
    fn dragging_a_divider_moves_width_between_neighbours_and_clamps() {
        let root = PaneNode::split(
            vec![
                PaneNode::Leaf(pane(&["a"])),
                PaneNode::Leaf(pane(&["b"])),
                PaneNode::Leaf(pane(&["c"])),
            ],
            Some(vec![0.25, 0.25, 0.5]),
        );
        let PaneNode::Split { id, .. } = &root else {
            panic!()
        };
        let ratios = |node: &PaneNode| node.split_ratios(id).unwrap().to_vec();
        let close = |a: &[f64], b: &[f64]| a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-9);

        assert!(close(
            &ratios(&root.dragging_divider(id, 0, 0.1)),
            &[0.35, 0.15, 0.5]
        ));
        assert!(close(
            &ratios(&root.dragging_divider(id, 1, -0.1)),
            &[0.25, 0.15, 0.6]
        ));
        // Dragging too far stops at the minimum width, and the sum is kept.
        assert!(close(
            &ratios(&root.dragging_divider(id, 0, 0.9)),
            &[0.45, 0.05, 0.5]
        ));
        assert!(close(
            &ratios(&root.dragging_divider(id, 0, -0.9)),
            &[0.05, 0.45, 0.5]
        ));
        assert_eq!(root.dragging_divider(id, 2, 0.1), root);
        assert_eq!(root.dragging_divider("missing", 0, 0.1), root);
        assert!(close(
            &ratios(&root.resetting_ratios()),
            &[1. / 3., 1. / 3., 1. / 3.]
        ));
    }

    #[test]
    fn default_workspace_tabs() {
        let claude = default_workspace_tab(None);
        assert_eq!(
            (claude.kind, claude.label.as_str()),
            (PaneTabKind::Claude, "Claude")
        );
        assert!(claude.terminal_id.is_some());

        let browser = default_workspace_tab(Some(PaneTabKind::Browser));
        assert_eq!(browser.browser_url.as_deref(), Some("https://google.com"));
        assert_eq!(browser.terminal_id, None);

        // Not offered as a default, so it falls back to Claude.
        assert_eq!(
            default_pane_option(Some(PaneTabKind::Editor)).kind,
            PaneTabKind::Claude
        );
        assert_eq!(
            default_pane_option(Some(PaneTabKind::PrDashboard)).tab_label,
            "Code Review"
        );
        let kinds: Vec<_> = DEFAULT_PANE_OPTIONS.iter().map(|o| o.kind).collect();
        assert_eq!(kinds, PaneTabKind::DEFAULT_WORKSPACE_KINDS);
    }
}
