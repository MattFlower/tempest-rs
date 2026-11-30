//! Language servers: starting them, speaking their protocol, and keeping
//! them told about the files open in the editor. No UI dependency.
//!
//! Ported from Tempest 2's `src/bun/lsp/`. So far: the wire format and the
//! record of open documents.

pub mod documents;
pub mod jsonrpc;
pub mod server;
