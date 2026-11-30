//! What the Tempest app, the `tempest-ptyd` daemon and the `tempest` CLI
//! agree on: the daemon's wire protocol and where its files live.

pub mod frame;
pub mod message;
pub mod paths;

/// Bumped only for a change an older daemon cannot be attached through.
/// Prefer additive changes: unknown ops are refused cleanly and unknown
/// frame types are skipped.
pub const PROTOCOL_VERSION: u32 = 1;
