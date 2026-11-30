//! Small shared types. String values match tempest2's `ipc-types.ts`, because
//! they are written to files both versions read.

use serde::{Deserialize, Serialize};

/// What a tab shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PaneTabKind {
    Claude,
    Pi,
    Codex,
    Antigravity,
    Shell,
    Browser,
    HistoryViewer,
    MarkdownViewer,
    Editor,
    ImageViewer,
    #[serde(rename = "prDashboard")]
    PrDashboard,
    KeymapHelp,
}

impl PaneTabKind {
    /// Kinds a new workspace may open with.
    pub const DEFAULT_WORKSPACE_KINDS: [PaneTabKind; 9] = [
        PaneTabKind::Claude,
        PaneTabKind::Pi,
        PaneTabKind::Codex,
        PaneTabKind::Antigravity,
        PaneTabKind::Shell,
        PaneTabKind::Browser,
        PaneTabKind::HistoryViewer,
        PaneTabKind::PrDashboard,
        PaneTabKind::KeymapHelp,
    ];

    /// The four terminal-hosted coding agents.
    pub fn is_agent(self) -> bool {
        matches!(
            self,
            Self::Claude | Self::Pi | Self::Codex | Self::Antigravity
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VcsType {
    Git,
    Jj,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ScriptRunMode {
    Modal,
    BottomPane,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_use_tempest2_spellings() {
        let json = |kind| serde_json::to_string(&kind).unwrap();
        assert_eq!(json(PaneTabKind::HistoryViewer), "\"historyViewer\"");
        assert_eq!(json(PaneTabKind::PrDashboard), "\"prDashboard\"");
        assert_eq!(json(PaneTabKind::Claude), "\"claude\"");
        assert_eq!(serde_json::to_string(&VcsType::Jj).unwrap(), "\"jj\"");
        assert_eq!(
            serde_json::to_string(&ScriptRunMode::BottomPane).unwrap(),
            "\"bottomPane\""
        );
    }
}
