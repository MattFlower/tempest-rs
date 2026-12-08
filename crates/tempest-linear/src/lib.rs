//! Linear: signing in, keeping the sign-in, and asking Linear's GraphQL API
//! about issues. No UI dependency; the app's Settings → Linear and New
//! Worktree's From Linear, and `tempest worktree create --from-issue TEM-9`,
//! are built on it.
//!
//! - [`oauth`]: "Connect with Linear": OAuth 2 with PKCE, Linear sending the
//!   browser back to a listener on this Mac's loopback. No client secret is
//!   needed or shipped.
//! - [`credentials`]: what a sign-in leaves (OAuth tokens or a personal API
//!   key), kept in the Keychain apart from agents' variables, and refreshed
//!   under a lock the app and the `tempest` command line share, since Linear
//!   rotates refresh tokens on every refresh.
//! - [`api`]: a typed client over Linear's GraphQL API: the signed-in person,
//!   one issue, and issue search by criteria.
//! - [`provider`]: the [`tempest_core::issue::IssueProvider`] for Linear.
//!
//! Everything here blocks on the network; call it off the main thread.

pub mod api;
pub mod claude;
pub mod credentials;
mod http;
pub mod oauth;
pub mod provider;

#[cfg(any(test, feature = "test-support"))]
pub mod fake;

pub use api::{
    CLAIM_ATTACHMENT_URL, ClaimOutcome, Comment, DEFAULT_CLAIM_VERIFY_DELAY, DoneTransition,
    IssueQuery, LinearClient, Mine, StateTransition, TeamWithStates, WorkflowState,
};
pub use claude::{ClaudeRunner, ProcessClaudeRunner};
pub use credentials::{Account, Auth, Connection, Credentials};
pub use http::Endpoints;
pub use provider::LinearIssueProvider;

/// What can go wrong talking to Linear.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// Neither a sign-in nor `LINEAR_API_KEY`.
    #[error("Tempest is not connected to Linear. Connect it in Settings → Linear.")]
    NotConnected,
    /// The sign-in can no longer be refreshed, or the key was refused.
    #[error(
        "Linear no longer accepts Tempest's sign-in ({0}). Connect again in Settings → Linear."
    )]
    SignInExpired(String),
    /// The request did not reach Linear, or its answer could not be read.
    #[error("Could not reach Linear: {0}")]
    Network(String),
    /// Linear answered with an error.
    #[error("Linear: {0}")]
    Api(String),
    /// A team does not have a workflow state with the configured name.
    #[error("{}", format_missing_state(.team_key, .state_name, .available))]
    MissingWorkflowState { team_key: String, state_name: String, available: Vec<String> },
    /// Keeping or reading the sign-in failed.
    #[error("Could not keep the Linear sign-in: {0}")]
    Store(String),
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

fn format_missing_state(team_key: &str, state_name: &str, available: &[String]) -> String {
    if available.is_empty() {
        format!("Linear team {team_key} has no status named \"{state_name}\".")
    } else {
        format!(
            "Linear team {team_key} has no status named \"{state_name}\". Available statuses: {}.",
            available.join(", ")
        )
    }
}
