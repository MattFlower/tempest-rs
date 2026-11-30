//! Language servers: starting them, speaking their protocol, and keeping
//! them told about the files open in the editor. No UI dependency.
//!
//! Ported from Tempest 2's `src/bun/lsp/`.

pub mod documents;
pub mod edits;
pub mod install;
pub mod jsonrpc;
pub mod recipes;
pub mod registry;
pub mod server;
