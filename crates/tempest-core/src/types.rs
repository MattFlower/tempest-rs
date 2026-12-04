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
    /// Kinds a new worktree may open with.
    pub const DEFAULT_WORKTREE_KINDS: [PaneTabKind; 9] = [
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
        matches!(self, Self::Claude | Self::Pi | Self::Codex | Self::Antigravity)
    }
}

/// The coding agents Tempest can run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentKind {
    Claude,
    Codex,
    Pi,
    Antigravity,
}

impl AgentKind {
    pub const ALL: [AgentKind; 4] =
        [AgentKind::Claude, AgentKind::Codex, AgentKind::Pi, AgentKind::Antigravity];

    pub fn parse(text: &str) -> Option<AgentKind> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == text)
    }

    /// The name used on the command line, in labels and on the wire.
    pub fn as_str(self) -> &'static str {
        match self {
            AgentKind::Claude => "claude",
            AgentKind::Codex => "codex",
            AgentKind::Pi => "pi",
            AgentKind::Antigravity => "antigravity",
        }
    }

    /// What a new tab for this agent is called.
    pub fn default_label(self) -> &'static str {
        match self {
            AgentKind::Claude => "Claude",
            AgentKind::Codex => "Codex",
            AgentKind::Pi => "Pi",
            AgentKind::Antigravity => "Antigravity",
        }
    }

    pub fn to_pane_tab_kind(self) -> PaneTabKind {
        match self {
            AgentKind::Claude => PaneTabKind::Claude,
            AgentKind::Codex => PaneTabKind::Codex,
            AgentKind::Pi => PaneTabKind::Pi,
            AgentKind::Antigravity => PaneTabKind::Antigravity,
        }
    }
}

impl std::fmt::Display for AgentKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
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
        assert_eq!(serde_json::to_string(&ScriptRunMode::BottomPane).unwrap(), "\"bottomPane\"");
    }
}
