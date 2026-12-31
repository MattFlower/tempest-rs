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
    Vibe,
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
    pub const DEFAULT_WORKTREE_KINDS: [PaneTabKind; 10] = [
        PaneTabKind::Claude,
        PaneTabKind::Pi,
        PaneTabKind::Codex,
        PaneTabKind::Antigravity,
        PaneTabKind::Vibe,
        PaneTabKind::Shell,
        PaneTabKind::Browser,
        PaneTabKind::HistoryViewer,
        PaneTabKind::PrDashboard,
        PaneTabKind::KeymapHelp,
    ];

    /// The five terminal-hosted coding agents.
    pub fn is_agent(self) -> bool {
        matches!(self, Self::Claude | Self::Pi | Self::Codex | Self::Antigravity | Self::Vibe)
    }

    /// Coding agents that can be launched through `omlx-cli launch <tool>`.
    pub fn supports_omlx(self) -> bool {
        matches!(self, Self::Claude | Self::Pi | Self::Codex | Self::Vibe)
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
    Vibe,
}

impl AgentKind {
    pub const ALL: [AgentKind; 5] = [
        AgentKind::Claude,
        AgentKind::Codex,
        AgentKind::Pi,
        AgentKind::Antigravity,
        AgentKind::Vibe,
    ];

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
            AgentKind::Vibe => "vibe",
        }
    }

    /// What a new tab for this agent is called.
    pub fn default_label(self) -> &'static str {
        match self {
            AgentKind::Claude => "Claude",
            AgentKind::Codex => "Codex",
            AgentKind::Pi => "Pi",
            AgentKind::Antigravity => "Antigravity",
            AgentKind::Vibe => "Mistral Vibe",
        }
    }

    /// Its name, if it can look at an image only when that is attached to the
    /// prompt: Mistral Vibe's tool for reading files does not take images.
    pub fn sees_attached_images_only(self) -> Option<&'static str> {
        (self == AgentKind::Vibe).then_some(self.default_label())
    }

    pub fn to_pane_tab_kind(self) -> PaneTabKind {
        match self {
            AgentKind::Claude => PaneTabKind::Claude,
            AgentKind::Codex => PaneTabKind::Codex,
            AgentKind::Pi => PaneTabKind::Pi,
            AgentKind::Antigravity => PaneTabKind::Antigravity,
            AgentKind::Vibe => PaneTabKind::Vibe,
        }
    }

    /// Whether this harness is supported by `omlx-cli launch <tool>`.
    pub fn supports_omlx(self) -> bool {
        self.omlx_tool_name().is_some()
    }

    /// The tool argument passed to `omlx-cli launch <tool>`, if supported.
    pub fn omlx_tool_name(self) -> Option<&'static str> {
        match self {
            AgentKind::Claude => Some("claude"),
            AgentKind::Codex => Some("codex"),
            AgentKind::Pi => Some("pi"),
            AgentKind::Vibe => Some("vibe"),
            AgentKind::Antigravity => None,
        }
    }

    /// What a new tab for this agent is called when launched through oMLX.
    pub fn omlx_label(self) -> String {
        format!("{} (oMLX)", self.default_label())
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

/// Asks Git for everything in a worktree that is not committed, also what the
/// user's settings leave out of `git status`: untracked files, and changes in
/// submodules. Files marked `--assume-unchanged` or `--skip-worktree` are
/// checked separately alongside this in `vcs::has_git_uncommitted_changes`.
pub(crate) const UNCOMMITTED_STATUS: [&str; 4] =
    ["status", "--porcelain", "--untracked-files=all", "--ignore-submodules=none"];

/// Why a worktree with changes that are not committed is not archived.
pub const UNCOMMITTED_CHANGES: &str = "it has uncommitted changes";

/// Why a worktree is not archived that has the only copy of commits in a
/// submodule, or in another repository in it: that is removed with it.
pub const SUBMODULE_COMMITS: &str =
    "a submodule or other repository in it has commits or stashes that are on no remote branch";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ScriptRunMode {
    Modal,
    BottomPane,
}

/// How a script's Run pane behaves when it starts and completes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ScriptOutputBehavior {
    /// Open the Run pane and leave the tab open after the script finishes.
    #[default]
    KeepOpen,
    /// Open the Run pane while running, and close it when the script succeeds.
    CloseOnComplete,
    /// Run in the background without opening the Run pane, and show a notification on completion.
    NotifyOnly,
}

impl ScriptOutputBehavior {
    pub const ALL: [Self; 3] = [Self::KeepOpen, Self::CloseOnComplete, Self::NotifyOnly];

    pub fn label(self) -> &'static str {
        match self {
            Self::KeepOpen => "Keep open",
            Self::CloseOnComplete => "Close on complete",
            Self::NotifyOnly => "Notify only",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::KeepOpen => "Open the Run pane and leave the tab open after the script finishes.",
            Self::CloseOnComplete => {
                "Open the Run pane while running, and close it when the script succeeds (stays open on failure)."
            }
            Self::NotifyOnly => {
                "Run in the background without opening the Run pane, and show a notification when it finishes."
            }
        }
    }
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
        assert_eq!(serde_json::to_string(&ScriptOutputBehavior::KeepOpen).unwrap(), "\"keepOpen\"");
        assert_eq!(
            serde_json::to_string(&ScriptOutputBehavior::CloseOnComplete).unwrap(),
            "\"closeOnComplete\""
        );
        assert_eq!(
            serde_json::to_string(&ScriptOutputBehavior::NotifyOnly).unwrap(),
            "\"notifyOnly\""
        );
    }
}
