//! What every source of past sessions offers, and one place to ask them all.

use serde::{Deserialize, Serialize};

use crate::message::ParsedMessage;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderId {
    Claude,
    Codex,
    Pi,
    Antigravity,
    Vibe,
}

/// Which sessions to list: every one, or those of one workspace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    All,
    Project,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSummary {
    pub file_path: String,
    pub first_prompt: String,
    /// ISO 8601.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modified_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    /// The folder the agent ran in, when it is known: what the paths its
    /// tools were given are relative to. Not part of what is said of a
    /// session elsewhere.
    #[serde(skip)]
    pub cwd: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallInfo {
    pub tool: String,
    /// Such as the file read or the command run.
    pub summary: String,
    /// The whole input, as JSON.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    pub input_param_count: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionMessage {
    /// `user`, `assistant` or `system`.
    #[serde(rename = "type")]
    pub kind: String,
    pub text: String,
    pub tool_calls: Vec<ToolCallInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    /// The folder the agent was working in, when known: what relative
    /// paths in its tool calls are of. Not part of what is said of a
    /// message elsewhere.
    #[serde(skip)]
    pub cwd: Option<String>,
}

impl From<&ParsedMessage> for SessionMessage {
    fn from(message: &ParsedMessage) -> Self {
        Self {
            kind: message.kind.as_str().to_owned(),
            text: message.text_content.clone().unwrap_or_default(),
            tool_calls: message
                .tool_calls
                .iter()
                .map(|call| ToolCallInfo {
                    tool: call.name.clone(),
                    summary: call.input_summary.clone(),
                    input: call.full_input.clone(),
                    input_param_count: call.input_param_count,
                })
                .collect(),
            timestamp: message.timestamp.clone(),
            cwd: message.cwd.clone(),
        }
    }
}

/// Newest first, by when each was last changed.
pub(crate) fn newest_first(sessions: &mut [SessionSummary]) {
    sessions.sort_by(|a, b| b.modified_at.cmp(&a.modified_at));
}

fn normalize_rel_path(path: &str) -> &str {
    path.trim().trim_start_matches("./")
}

/// Whether `recorded` (an edit/write tool call's target path) refers to
/// `target` without matching a different directory's same-named file or a
/// filename that merely ends with `target`'s basename (e.g. `src/notmain.rs`
/// must not match `src/main.rs`, and `src/client/config.rs` must not match
/// `src/server/config.rs`).
fn edit_path_matches(recorded: &str, target: &str) -> bool {
    let recorded = normalize_rel_path(recorded);
    let target = normalize_rel_path(target);
    if recorded.is_empty() || target.is_empty() {
        return false;
    }
    if recorded == target {
        return true;
    }
    if !recorded.starts_with('/') && target.ends_with(recorded) {
        return target[..target.len() - recorded.len()].ends_with('/');
    }
    if !target.starts_with('/') && recorded.ends_with(target) {
        return recorded[..recorded.len() - target.len()].ends_with('/');
    }
    false
}

/// Whether any message edits or writes this file, going by what each
/// tool call says about itself.
pub(crate) fn edits_file(messages: &[ParsedMessage], file_path: &str) -> bool {
    let quoted_target = serde_json::to_string(file_path).ok();
    messages
        .iter()
        .filter(|message| message.kind == crate::message::MessageKind::Assistant)
        .flat_map(|message| &message.tool_calls)
        .filter(|call| call.name == "Edit" || call.name == "Write")
        .any(|call| {
            edit_path_matches(&call.input_summary, file_path)
                || call.full_input.as_deref().is_some_and(|input| {
                    quoted_target.as_deref().is_some_and(|quoted| input.contains(quoted))
                })
        })
}

/// Sessions whose first prompt contains the query, whatever its case:
/// what search comes to without ripgrep.
pub(crate) fn matching_first_prompt(
    sessions: Vec<SessionSummary>,
    query: &str,
) -> Vec<SessionSummary> {
    let query = query.to_lowercase();
    sessions.into_iter().filter(|s| s.first_prompt.to_lowercase().contains(&query)).collect()
}

/// One agent's past sessions.
///
/// Implementations synchronize their own internal state with short locks so
/// that slow disk scans, searches and transcript reads run without blocking
/// concurrent readers.
pub trait HistoryProvider: Send + Sync {
    fn id(&self) -> ProviderId;

    /// Whether [`HistoryProvider::search`] looks inside sessions, rather
    /// than only at their first prompts.
    fn search_available(&self) -> bool;

    /// Load what was cached and scan for what is new. Safe to call again.
    fn initialize(&self);

    /// `workspace` is an absolute path; it matters for [`Scope::Project`].
    fn sessions(&self, scope: Scope, workspace: Option<&str>) -> Vec<SessionSummary>;

    fn search(&self, query: &str, scope: Scope, workspace: Option<&str>) -> Vec<SessionSummary>;

    fn messages(&self, session_file: &str) -> Vec<SessionMessage>;

    /// Whether a session file is one of this provider's.
    fn owns(&self, session_file: &str) -> bool;

    /// The sessions in which the agent edited or wrote this file.
    fn sessions_touching_file(
        &self,
        file_path: &str,
        scope: Scope,
        workspace: Option<&str>,
    ) -> Vec<SessionSummary>;

    /// Whether a session is worth reading to find out which of these
    /// files the agent edited or wrote in it. A provider that keeps no
    /// record of what its sessions edited says yes: the reading decides.
    fn may_have_edited(&self, session_file: &str, file_paths: &[String]) -> bool {
        let _ = (session_file, file_paths);
        true
    }

    /// Scan again for new and changed sessions.
    fn refresh(&self);

    /// What to give the agent to continue a session: Claude's session
    /// id, Codex's, Antigravity's conversation id, Pi's session file.
    fn resume_id(&self, session_file: &str) -> Option<String>;
}

/// Every provider there is, with messages routed to the one that owns a file.
#[derive(Default)]
pub struct Aggregator {
    providers: Vec<Box<dyn HistoryProvider>>,
}

impl Aggregator {
    /// Add a provider, in place of any other with the same id.
    pub fn register(&mut self, provider: Box<dyn HistoryProvider>) {
        self.providers.retain(|existing| existing.id() != provider.id());
        self.providers.push(provider);
    }

    pub fn provider(&self, id: ProviderId) -> Option<&(dyn HistoryProvider + 'static)> {
        self.providers.iter().find(|provider| provider.id() == id).map(Box::as_ref)
    }

    pub fn providers(&self) -> impl Iterator<Item = &(dyn HistoryProvider + 'static)> {
        self.providers.iter().map(Box::as_ref)
    }

    /// A session's messages, from whichever provider owns the file. A file
    /// nobody owns is tried as a Claude session.
    pub fn messages(&self, session_file: &str) -> Vec<SessionMessage> {
        match self.owner(session_file) {
            Some(index) => self.providers[index].messages(session_file),
            None => Vec::new(),
        }
    }

    /// The provider that owns a session file; one nobody owns is Claude's.
    fn owner(&self, session_file: &str) -> Option<usize> {
        self.providers.iter().position(|provider| provider.owns(session_file)).or_else(|| {
            self.providers.iter().position(|provider| provider.id() == ProviderId::Claude)
        })
    }

    /// A session's messages, if it may have edited or written any of
    /// these files: `None` when its provider knows that it did not. The
    /// session is read once at most.
    pub fn messages_if_edited(
        &self,
        session_file: &str,
        file_paths: &[String],
    ) -> Option<Vec<SessionMessage>> {
        let owner = self.owner(session_file)?;
        let provider = &self.providers[owner];
        provider.may_have_edited(session_file, file_paths).then(|| provider.messages(session_file))
    }

    pub fn initialize_all(&self) {
        for provider in &self.providers {
            provider.initialize();
        }
    }

    pub fn refresh_all(&self) {
        for provider in &self.providers {
            provider.refresh();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::{MessageKind, ToolCall};

    fn edit_msg(path: &str) -> ParsedMessage {
        ParsedMessage {
            kind: MessageKind::Assistant,
            uuid: None,
            timestamp: None,
            session_id: None,
            git_branch: None,
            cwd: None,
            text_content: None,
            tool_calls: vec![ToolCall {
                name: "Edit".to_owned(),
                input_summary: path.to_owned(),
                full_input: Some(format!(r#"{{"path":"{path}"}}"#)),
                input_param_count: 1,
            }],
            searchable_text: None,
        }
    }

    #[test]
    fn edits_file_respects_directory_and_filename_boundaries() {
        let client_cfg = [edit_msg("src/client/config.rs")];
        assert!(edits_file(&client_cfg, "src/client/config.rs"));
        assert!(edits_file(&client_cfg, "/ws/app/src/client/config.rs"));
        assert!(!edits_file(&client_cfg, "src/server/config.rs"));
        assert!(!edits_file(&client_cfg, "/ws/app/src/server/config.rs"));

        let notmain = [edit_msg("src/notmain.rs")];
        assert!(edits_file(&notmain, "src/notmain.rs"));
        assert!(!edits_file(&notmain, "src/main.rs"));
        assert!(!edits_file(&notmain, "/ws/app/src/main.rs"));

        let abs = [edit_msg("/ws/app/src/main.rs")];
        assert!(edits_file(&abs, "/ws/app/src/main.rs"));
        assert!(edits_file(&abs, "src/main.rs"));
        assert!(!edits_file(&abs, "/ws/other/src/main.rs"));
    }
}
