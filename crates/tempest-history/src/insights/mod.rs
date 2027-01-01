//! What a session has done so far, read from its transcript: the files
//! it changed, the pages it showed, the pull requests it opened, what it
//! looked up, and how full its context window is. This is what the
//! Session panel shows.

mod accumulator;
pub mod antigravity;
pub mod baseline;
pub mod claude;
pub mod codex;
pub mod pi;
pub mod service;
mod shell;
pub mod vibe;

pub use accumulator::{
    Accumulator, Artifact, ArtifactKind, ChangedFile, ContextKey, FileBackup, FileEditOp, PlanFile,
    PullRequest, ReplaceEdit, Source, SourceKind,
};
pub(crate) use accumulator::{as_object, flatten_text, length};
