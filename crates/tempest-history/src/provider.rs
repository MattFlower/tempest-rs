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

/// Whether any message edits or writes this file, going by what each
/// tool call says about itself.
pub(crate) fn edits_file(messages: &[ParsedMessage], file_path: &str) -> bool {
    let file_name = file_path.rsplit('/').next().unwrap_or(file_path);
    messages
        .iter()
        .filter(|message| message.kind == crate::message::MessageKind::Assistant)
        .flat_map(|message| &message.tool_calls)
        .filter(|call| call.name == "Edit" || call.name == "Write")
        .any(|call| {
            call.input_summary.contains(file_path)
                || call.input_summary.contains(file_name)
                || call.full_input.as_deref().is_some_and(|input| input.contains(file_path))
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
pub trait HistoryProvider: Send {
    fn id(&self) -> ProviderId;

    /// Whether [`HistoryProvider::search`] looks inside sessions, rather
    /// than only at their first prompts.
    fn search_available(&self) -> bool;

    /// Load what was cached and scan for what is new. Safe to call again.
    fn initialize(&mut self);

    /// `workspace` is an absolute path; it matters for [`Scope::Project`].
    fn sessions(&mut self, scope: Scope, workspace: Option<&str>) -> Vec<SessionSummary>;

    fn search(&mut self, query: &str, scope: Scope, workspace: Option<&str>)
    -> Vec<SessionSummary>;

    fn messages(&mut self, session_file: &str) -> Vec<SessionMessage>;

    /// Whether a session file is one of this provider's.
    fn owns(&self, session_file: &str) -> bool;

    /// The sessions in which the agent edited or wrote this file.
    fn sessions_touching_file(
        &mut self,
        file_path: &str,
        scope: Scope,
        workspace: Option<&str>,
    ) -> Vec<SessionSummary>;

    /// Whether a session is worth reading to find out which of these
    /// files the agent edited or wrote in it. A provider that keeps no
    /// record of what its sessions edited says yes: the reading decides.
    fn may_have_edited(&mut self, session_file: &str, file_paths: &[String]) -> bool {
        let _ = (session_file, file_paths);
        true
    }

    /// Scan again for new and changed sessions.
    fn refresh(&mut self);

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

    pub fn provider(&mut self, id: ProviderId) -> Option<&mut (dyn HistoryProvider + 'static)> {
        self.providers.iter_mut().find(|provider| provider.id() == id).map(Box::as_mut)
    }

    pub fn providers(&mut self) -> impl Iterator<Item = &mut (dyn HistoryProvider + 'static)> {
        self.providers.iter_mut().map(Box::as_mut)
    }

    /// A session's messages, from whichever provider owns the file. A file
    /// nobody owns is tried as a Claude session.
    pub fn messages(&mut self, session_file: &str) -> Vec<SessionMessage> {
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
        &mut self,
        session_file: &str,
        file_paths: &[String],
    ) -> Option<Vec<SessionMessage>> {
        let owner = self.owner(session_file)?;
        let provider = &mut self.providers[owner];
        provider.may_have_edited(session_file, file_paths).then(|| provider.messages(session_file))
    }

    pub fn initialize_all(&mut self) {
        for provider in &mut self.providers {
            provider.initialize();
        }
    }

    pub fn refresh_all(&mut self) {
        for provider in &mut self.providers {
            provider.refresh();
        }
    }
}
