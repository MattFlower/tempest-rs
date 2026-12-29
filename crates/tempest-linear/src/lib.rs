//! Linear and ptrack: signing in, keeping the sign-in, and asking their
//! GraphQL API about issues. No UI dependency; the app's Settings → Linear and
//! Settings → ptrack, New Worktree's From Linear and From ptrack, and
//! `tempest worktree create --from-issue TEM-9`, are built on it.
//!
//! ptrack is self-hosted and answers the part of Linear's API used here, so
//! one client serves both ([`IssueTracker`] says which). What differs is the
//! sign-in: a server's address and one of its API keys ([`ptrack`]).
//!
//! - [`oauth`]: "Connect with Linear": OAuth 2 with PKCE, Linear sending the
//!   browser back to a listener on this Mac's loopback. No client secret is
//!   needed or shipped.
//! - [`credentials`]: what a sign-in leaves (OAuth tokens or a personal API
//!   key), kept in the Keychain apart from agents' variables, and refreshed
//!   under a lock the app and the `tempest` command line share, since Linear
//!   rotates refresh tokens on every refresh.
//! - [`api`]: a typed client over Linear's GraphQL API: the signed-in person,
//!   one issue and the images it shows, and issue search by criteria.
//! - [`provider`]: the [`tempest_core::issue::IssueProvider`] for either, and
//!   which of the two a repository uses.
//!
//! Everything here blocks on the network; call it off the main thread.

pub mod api;
pub mod claude;
pub mod credentials;
mod http;
pub mod oauth;
pub mod provider;
pub mod ptrack;
mod redact;

#[cfg(any(test, feature = "test-support"))]
pub mod fake;

pub use api::{
    CLAIM_ATTACHMENT_URL, ClaimOutcome, Comment, DEFAULT_CLAIM_VERIFY_DELAY, DoneTransition,
    IssueQuery, LinearClient, Mine, ReleaseClaimOutcome, StateTransition, TeamWithStates,
    WorkflowState,
};
pub use claude::{ClaudeRunner, ProcessClaudeRunner};
pub use credentials::{Account, Auth, Connection, Credentials, MemoryStore, Saved};
pub use http::Endpoints;
pub use provider::{
    LinearIssueProvider, Providers, finish_issue, from_paths as providers_from_paths, tracker_of,
};
pub use ptrack::{READ_PERMISSION, WRITE_PERMISSION, mcp_url};
use tempest_core::config::IssueTracker;
use tempest_core::issue::{one_line, one_line_error};

/// What can go wrong talking to Linear or ptrack.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// Neither a sign-in nor a key in the environment.
    #[error("Tempest is not connected to {0}. Connect it in Settings → {0}.")]
    NotConnected(IssueTracker),
    /// The sign-in can no longer be refreshed, or the key was refused.
    #[error("{0} no longer accepts Tempest's sign-in ({1}). Connect again in Settings → {0}.")]
    SignInExpired(IssueTracker, String),
    /// The request did not reach the tracker, or its answer could not be read.
    #[error("Could not reach {0}: {1}")]
    Network(IssueTracker, String),
    /// The tracker answered with an error.
    #[error("{0}: {1}")]
    Api(IssueTracker, String),
    /// A team does not have a workflow state with the configured name.
    #[error("{}", format_missing_state(*.tracker, .team_key, .state_name, .available))]
    MissingWorkflowState {
        tracker: IssueTracker,
        team_key: String,
        state_name: String,
        available: Vec<String>,
    },
    /// Keeping or reading the sign-in failed.
    #[error("Could not keep the {0} sign-in: {1}")]
    Store(IssueTracker, String),
    /// Disconnecting could not revoke the sign-in at Linear, so it was kept.
    #[error(
        "Tempest is still connected: Linear could not be told to revoke its sign-in ({0}). Try Disconnect again once Linear can be reached."
    )]
    NotRevoked(String),
    /// A new sign-in was not kept, because the one it would replace could
    /// not be revoked at Linear.
    #[error(
        "Tempest kept its current Linear sign-in: Linear could not be told to revoke it ({0}), and replacing it would leave it active. Try again once Linear can be reached."
    )]
    NotReplaced(String),
    /// Signing in did not finish.
    #[error("{0}")]
    SignIn(String),
}

pub type Result<T> = std::result::Result<T, Error>;

fn format_missing_state(
    tracker: IssueTracker,
    team_key: &str,
    state_name: &str,
    available: &[String],
) -> String {
    let team_key = one_line_error(&team_key);
    let state_name = one_line(state_name);
    let available: Vec<String> = available.iter().map(|name| one_line(name)).collect();
    if available.is_empty() {
        format!("{tracker} team {team_key} has no status named \"{state_name}\".")
    } else {
        format!(
            "{tracker} team {team_key} has no status named \"{state_name}\". Available statuses: {}.",
            available.join(", ")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_in_an_error_are_shown_on_one_line() {
        let missing = Error::MissingWorkflowState {
            tracker: IssueTracker::Linear,
            team_key: "OPS\nWest".into(),
            state_name: "In\nProgress".into(),
            available: vec!["To\ndo".into()],
        };
        assert_eq!(
            missing.to_string(),
            "Linear team OPS · West has no status named \"In Progress\". Available statuses: To do."
        );
    }
}
