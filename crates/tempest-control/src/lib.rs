//! Agent control: what the `tempest` command line and the MCP tools ask of
//! the app, such as launching an agent in a tab, sending it a message,
//! reading its output and waiting for it.
//!
//! This crate holds the vocabulary both sides share and the text handling
//! around messages. It has no UI dependency.

pub mod args;
pub mod browser;
pub mod cli;
pub mod cloud;
pub mod computer;
pub mod format;
pub mod host_images;
pub mod host_launch;
pub mod inbox;
pub mod manual;
pub mod mcp;
pub mod old_names;
pub mod placement;
pub mod resolve;
pub mod review;
pub mod schedule;
pub mod service;
pub mod text;
pub mod time;
pub mod types;
pub mod windows_agent;

pub use inbox::{InboxScope, append as append_inbox, scoped_key as scoped_inbox_key};

/// Whether the exact sanitized system message (`from_agent_id == None`) has
/// already been recorded as delivered in `scope`'s scoped inbox.
pub fn scoped_inbox_has_delivered_system_message(
    paths: &tempest_core::config::Paths,
    scope: &InboxScope<'_>,
    message: &str,
) -> bool {
    let cleaned = text::sanitize_message(message);
    inbox::read_scoped(paths, scope).iter().any(|entry| {
        entry.from_agent_id.is_none()
            && entry.status == types::InboxStatus::Delivered
            && entry.text == cleaned
    })
}
