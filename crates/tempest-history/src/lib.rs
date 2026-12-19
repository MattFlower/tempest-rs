//! Past agent sessions: reading the transcripts that Claude, Codex, Pi
//! and Antigravity leave on disk. No UI dependency.
//!
//! Everything here reads files and blocks; callers run it off the main thread.

pub mod ai_context;
pub mod antigravity;
pub mod antigravity_store;
mod cache_file;
pub mod claude;
pub mod claude_cache;
pub mod claude_store;
pub mod codex;
pub mod codex_store;
pub mod insights;
mod lru;
pub mod message;
pub mod pi;
pub mod pi_store;
pub mod provider;
pub mod ripgrep;
pub mod stream;
pub mod vibe;
pub mod vibe_store;

pub use message::{MessageKind, ParsedMessage, ToolCall};
pub use provider::{
    Aggregator, HistoryProvider, ProviderId, Scope, SessionMessage, SessionSummary, ToolCallInfo,
};
