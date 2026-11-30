//! Past agent sessions: reading the transcripts that Claude, Codex, Pi
//! and Antigravity leave on disk. No UI dependency.

pub mod claude;
pub mod message;

pub use message::{MessageKind, ParsedMessage, ToolCall};
