//! Tab control state machine (`UserOwned` / `AgentDriving` / `UserDriving` / `Revoked`),
//! handoff landing-origin promotion, and per-worktree isolated store UUID derivation.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::policy::{Origin, check_agent_origin, is_local_dev_origin};
use crate::config::BrowserAutomationConfig;

/// Serialized control state label reported by `browser_tabs` / `tempest browser list`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlStateKind {
    UserOwned,
    AgentDriving,
    UserDriving,
    Revoked,
}

/// Why an agent's attempt to access or drive a browser tab was rejected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AccessDenied {
    /// Tab is a normal user-owned tab (`defaultDataStore`) — agents have zero access.
    NotAuthorized,
    /// Tab belongs to a different worktree than the calling agent.
    WrongWorktree,
    /// The user currently has control (via Take over or `browser_request_user`).
    UserDriving,
    /// The user permanently stopped agent control on this tab.
    Revoked,
}

impl AccessDenied {
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotAuthorized => "tab_not_authorized",
            Self::WrongWorktree => "cross_worktree_forbidden",
            Self::UserDriving => "user_driving",
            Self::Revoked => "tab_revoked",
        }
    }

    pub fn status(&self) -> u16 {
        match self {
            Self::UserDriving => 409,
            Self::NotAuthorized | Self::WrongWorktree | Self::Revoked => 403,
        }
    }

    pub fn message(&self) -> &'static str {
        match self {
            Self::NotAuthorized => {
                "This tab is owned by the user and is not authorized for agent access."
            }
            Self::WrongWorktree => "Agents may only access browser tabs in their own worktree.",
            Self::UserDriving => {
                "The user is currently driving this tab; wait until they hand control back."
            }
            Self::Revoked => "The user stopped agent control on this tab.",
        }
    }
}

/// Ownership and driving state of a single browser tab.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ControlState {
    /// Normal browsing tab using the user's `defaultDataStore`. Agents have zero access.
    #[default]
    UserOwned,
    /// Agent actively drives this isolated tab; overlay and `isTrusted` input lock are on.
    AgentDriving(AgentSession),
    /// User temporarily drives this isolated tab (after `browser_request_user` or `Take over`).
    /// Overlay, input lock, and console capture are OFF; all agent calls fail with `user_driving`.
    UserDriving {
        session: AgentSession,
        /// Reason passed by `browser_request_user`, or `None` for unilateral Take over.
        reason: Option<String>,
        /// True when an agent's `browser_request_user` call is actively awaiting handback.
        pending_handoff: bool,
    },
    /// User clicked Stop (or cancelled a handoff while on an unapproved origin).
    Revoked { worktree: String },
}

/// Metadata for an isolated agent-driven browser tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentSession {
    pub agent_id: Option<String>,
    pub agent_label: String,
    pub worktree: String,
    pub allowed_origins: BTreeSet<String>,
    pub current_action: Option<String>,
    pub ephemeral: bool,
}

impl ControlState {
    /// Create a fresh `AgentDriving` state for a tab opened by an agent.
    pub fn agent_driving(
        agent_id: Option<String>,
        agent_label: impl Into<String>,
        worktree: impl Into<String>,
        ephemeral: bool,
    ) -> Self {
        let label = agent_label.into();
        let agent_label = if label.trim().is_empty() { "Agent".to_owned() } else { label };
        Self::AgentDriving(AgentSession {
            agent_id,
            agent_label,
            worktree: worktree.into(),
            allowed_origins: BTreeSet::new(),
            current_action: None,
            ephemeral,
        })
    }

    pub fn kind(&self) -> ControlStateKind {
        match self {
            Self::UserOwned => ControlStateKind::UserOwned,
            Self::AgentDriving(_) => ControlStateKind::AgentDriving,
            Self::UserDriving { .. } => ControlStateKind::UserDriving,
            Self::Revoked { .. } => ControlStateKind::Revoked,
        }
    }

    pub fn is_agent_driving(&self) -> bool {
        matches!(self, Self::AgentDriving(_))
    }

    pub fn is_user_driving(&self) -> bool {
        matches!(self, Self::UserDriving { .. })
    }

    pub fn is_isolated_agent_tab(&self) -> bool {
        !matches!(self, Self::UserOwned)
    }

    pub fn session(&self) -> Option<&AgentSession> {
        match self {
            Self::AgentDriving(session) | Self::UserDriving { session, .. } => Some(session),
            Self::UserOwned | Self::Revoked { .. } => None,
        }
    }

    pub fn session_mut(&mut self) -> Option<&mut AgentSession> {
        match self {
            Self::AgentDriving(session) | Self::UserDriving { session, .. } => Some(session),
            Self::UserOwned | Self::Revoked { .. } => None,
        }
    }

    pub fn agent_label(&self) -> Option<&str> {
        self.session().map(|s| s.agent_label.as_str())
    }

    pub fn allowed_origins(&self) -> Option<&BTreeSet<String>> {
        self.session().map(|s| &s.allowed_origins)
    }

    pub fn set_action(&mut self, action: Option<String>) {
        if let Self::AgentDriving(session) = self {
            session.current_action = action;
        }
    }

    /// Verify that an agent in `caller_worktree` may drive or inspect this tab right now.
    pub fn check_agent_access(&self, caller_worktree: &str) -> Result<(), AccessDenied> {
        match self {
            Self::UserOwned => Err(AccessDenied::NotAuthorized),
            Self::Revoked { worktree } => {
                if worktree != caller_worktree {
                    Err(AccessDenied::WrongWorktree)
                } else {
                    Err(AccessDenied::Revoked)
                }
            }
            Self::UserDriving { session, .. } => {
                if session.worktree != caller_worktree {
                    Err(AccessDenied::WrongWorktree)
                } else {
                    Err(AccessDenied::UserDriving)
                }
            }
            Self::AgentDriving(session) => {
                if session.worktree != caller_worktree {
                    Err(AccessDenied::WrongWorktree)
                } else {
                    Ok(())
                }
            }
        }
    }

    /// Agent requests a temporary human handoff (`browser_request_user`).
    pub fn request_user(&mut self, reason: String) -> bool {
        if !matches!(self, Self::AgentDriving(_)) {
            return false;
        }
        let Self::AgentDriving(mut session) = std::mem::take(self) else {
            unreachable!();
        };
        session.current_action = None;
        *self = Self::UserDriving { session, reason: Some(reason), pending_handoff: true };
        true
    }

    /// User unilaterally clicks **Take over** during `AgentDriving`.
    pub fn take_over(&mut self) -> bool {
        if !matches!(self, Self::AgentDriving(_)) {
            return false;
        }
        let Self::AgentDriving(mut session) = std::mem::take(self) else {
            unreachable!();
        };
        session.current_action = None;
        *self = Self::UserDriving { session, reason: None, pending_handoff: false };
        true
    }

    /// User clicks **Hand back to agent** from `UserDriving`.
    ///
    /// Requires `landing_url` to be an `http(s)` URL (or `about:blank`); refuses
    /// local `file://` or unknown schemes while preserving `UserDriving`.
    ///
    /// Promotes **only** the final landing `http(s)` origin (never intermediate
    /// OAuth/IdP origins) to the tab's session allowlist when it is not already
    /// a local dev origin or already allowed. Returns the newly added origin, if any.
    pub fn hand_back(&mut self, landing_url: &str) -> Option<(bool, Option<String>)> {
        if !matches!(self, Self::UserDriving { .. }) {
            return None;
        }
        let parsed = Origin::parse(landing_url);
        let is_blank = landing_url.trim().eq_ignore_ascii_case("about:blank");
        if parsed.is_none() && !is_blank {
            return None;
        }
        let Self::UserDriving { mut session, .. } = std::mem::take(self) else {
            unreachable!();
        };
        let added = parsed.and_then(|origin| {
            if origin.is_local_dev() {
                return None;
            }
            let canon = origin.canonical();
            session.allowed_origins.insert(canon.clone()).then_some(canon)
        });
        *self = Self::AgentDriving(session);
        Some((true, added))
    }

    /// User clicks **Cancel** on an active `browser_request_user` handoff.
    ///
    /// Never promotes any origin. If the tab is currently on an origin that is
    /// not allowed for `AgentDriving` (e.g. an external SSO/login page), revokes
    /// agent control so the agent cannot inspect the unapproved page; otherwise
    /// returns the tab to `AgentDriving`.
    pub fn cancel_handoff(
        &mut self,
        current_url: &str,
        config: Option<&BrowserAutomationConfig>,
    ) -> bool {
        if !matches!(self, Self::UserDriving { .. }) {
            return false;
        }
        let Self::UserDriving { session, .. } = std::mem::take(self) else {
            unreachable!();
        };
        if check_agent_origin(current_url, &session.allowed_origins, config).is_allowed() {
            *self = Self::AgentDriving(session);
        } else {
            *self = Self::Revoked { worktree: session.worktree };
        }
        true
    }

    /// User clicks **Stop**: permanently revokes agent control on this tab.
    pub fn stop(&mut self) -> bool {
        match std::mem::take(self) {
            Self::AgentDriving(session) | Self::UserDriving { session, .. } => {
                *self = Self::Revoked { worktree: session.worktree };
                true
            }
            other => {
                *self = other;
                false
            }
        }
    }

    /// If handing back right now on `current_url` would grant a new non-local
    /// origin to this tab, returns that origin's display host (e.g. `"staging.myapp.com"`).
    pub fn pending_origin_grant_display(&self, current_url: &str) -> Option<String> {
        let Self::UserDriving { session, .. } = self else {
            return None;
        };
        let origin = Origin::parse(current_url)?;
        if origin.is_local_dev() || session.allowed_origins.contains(&origin.canonical()) {
            return None;
        }
        Some(origin.display_host())
    }
}

/// Deterministic RFC-4122 UUID derived from `(worktree_path, "tempest-agent")`
/// for macOS 14+ `WKWebsiteDataStore.dataStoreForIdentifier:`.
pub fn worktree_store_uuid(worktree_path: &str) -> uuid::Uuid {
    let mut hasher = Sha256::new();
    hasher.update(b"tempest-agent-website-data-store:v1:");
    hasher.update(worktree_path.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    // Set version 5 (0101) and RFC 4122 variant (10xx).
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes)
}

/// Whether `url` is a local dev origin (re-exported convenience for UI labels).
pub fn is_local_origin(url: &str) -> bool {
    is_local_dev_origin(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_owned_tabs_deny_agent_access() {
        let state = ControlState::UserOwned;
        assert_eq!(state.check_agent_access("/repo/wt"), Err(AccessDenied::NotAuthorized));
    }

    #[test]
    fn agent_driving_checks_worktree_scoping() {
        let state = ControlState::agent_driving(Some("a1".into()), "Claude", "/repo/wt-a", false);
        assert_eq!(state.check_agent_access("/repo/wt-a"), Ok(()));
        assert_eq!(state.check_agent_access("/repo/wt-b"), Err(AccessDenied::WrongWorktree));
    }

    #[test]
    fn handoff_locks_out_agent_and_promotes_only_landing_origin() {
        let mut state = ControlState::agent_driving(Some("a1".into()), "Claude", "/repo/wt", false);
        assert!(state.request_user("Log in to staging".into()));
        assert_eq!(state.kind(), ControlStateKind::UserDriving);
        assert_eq!(state.check_agent_access("/repo/wt"), Err(AccessDenied::UserDriving));

        // While user is on an IdP, the banner previews that origin, not yet granted.
        assert_eq!(
            state.pending_origin_grant_display("https://accounts.google.com/o/oauth2"),
            Some("accounts.google.com".into())
        );
        // User completes login and lands on staging.myapp.com.
        assert_eq!(
            state.pending_origin_grant_display("https://staging.myapp.com/dashboard"),
            Some("staging.myapp.com".into())
        );

        let (_, added) = state.hand_back("https://staging.myapp.com/dashboard").unwrap();
        assert_eq!(added.as_deref(), Some("https://staging.myapp.com"));
        assert_eq!(state.kind(), ControlStateKind::AgentDriving);
        assert_eq!(state.check_agent_access("/repo/wt"), Ok(()));

        let origins = state.allowed_origins().unwrap();
        assert!(origins.contains("https://staging.myapp.com"));
        assert!(!origins.contains("https://accounts.google.com"));
    }

    #[test]
    fn cancel_on_unapproved_origin_revokes_instead_of_exposing_page() {
        let mut state = ControlState::agent_driving(Some("a1".into()), "Claude", "/repo/wt", false);
        assert!(state.request_user("Log in".into()));
        // User navigated to an external login page and clicked Cancel.
        assert!(state.cancel_handoff("https://accounts.google.com/signin", None));
        assert_eq!(state.kind(), ControlStateKind::Revoked);
        assert_eq!(state.check_agent_access("/repo/wt"), Err(AccessDenied::Revoked));
    }

    #[test]
    fn cancel_on_localhost_returns_to_agent_driving() {
        let mut state = ControlState::agent_driving(Some("a1".into()), "Claude", "/repo/wt", false);
        assert!(state.request_user("Check modal".into()));
        assert!(state.cancel_handoff("http://localhost:3000/home", None));
        assert_eq!(state.kind(), ControlStateKind::AgentDriving);
        assert_eq!(state.check_agent_access("/repo/wt"), Ok(()));
    }

    #[test]
    fn take_over_and_stop_transitions() {
        let mut state = ControlState::agent_driving(Some("a1".into()), "Codex", "/repo/wt", false);
        assert!(state.take_over());
        assert_eq!(state.kind(), ControlStateKind::UserDriving);
        assert_eq!(state.check_agent_access("/repo/wt"), Err(AccessDenied::UserDriving));

        let (_, added) = state.hand_back("http://localhost:5173/").unwrap();
        assert_eq!(added, None);
        assert_eq!(state.kind(), ControlStateKind::AgentDriving);

        assert!(state.stop());
        assert_eq!(state.kind(), ControlStateKind::Revoked);
        assert_eq!(state.check_agent_access("/repo/wt"), Err(AccessDenied::Revoked));
        assert!(!state.take_over());
        assert!(state.hand_back("http://localhost:5173/").is_none());
    }

    #[test]
    fn failed_state_transitions_preserve_prior_state() {
        let mut driving =
            ControlState::agent_driving(Some("a1".into()), "Claude", "/repo/wt", false);
        assert!(driving.hand_back("http://localhost:3000").is_none());
        assert_eq!(driving.kind(), ControlStateKind::AgentDriving);
        assert!(!driving.cancel_handoff("http://localhost:3000", None));
        assert_eq!(driving.kind(), ControlStateKind::AgentDriving);

        assert!(driving.request_user("Sign in".into()));
        assert_eq!(driving.kind(), ControlStateKind::UserDriving);
        // Overlapping request_user or take_over must NOT clobber UserDriving.
        assert!(!driving.request_user("Second handoff".into()));
        assert_eq!(driving.kind(), ControlStateKind::UserDriving);
        assert!(!driving.take_over());
        assert_eq!(driving.kind(), ControlStateKind::UserDriving);
        assert!(driving.session().is_some());

        // Handback on file:// or non-http(s) scheme must be refused and keep UserDriving.
        assert!(driving.hand_back("file:///etc/passwd").is_none());
        assert_eq!(driving.kind(), ControlStateKind::UserDriving);
        assert!(driving.hand_back("javascript:alert(1)").is_none());
        assert_eq!(driving.kind(), ControlStateKind::UserDriving);

        // Revoked state stays Revoked after rejected transitions.
        assert!(driving.stop());
        assert_eq!(driving.kind(), ControlStateKind::Revoked);
        assert!(!driving.request_user("Nope".into()));
        assert_eq!(driving.kind(), ControlStateKind::Revoked);
        assert!(!driving.take_over());
        assert_eq!(driving.kind(), ControlStateKind::Revoked);
        assert!(driving.hand_back("http://localhost:3000").is_none());
        assert_eq!(driving.kind(), ControlStateKind::Revoked);
        assert!(!driving.cancel_handoff("http://localhost:3000", None));
        assert_eq!(driving.kind(), ControlStateKind::Revoked);
    }

    #[test]
    fn worktree_store_uuid_is_deterministic_and_distinct() {
        let a1 = worktree_store_uuid("/tmp/repo/wt-a");
        let a2 = worktree_store_uuid("/tmp/repo/wt-a");
        let b = worktree_store_uuid("/tmp/repo/wt-b");
        assert_eq!(a1, a2);
        assert_ne!(a1, b);
    }
}
