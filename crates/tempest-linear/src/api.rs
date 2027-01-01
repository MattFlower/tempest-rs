//! A typed client over Linear's GraphQL API, or a ptrack server's, which
//! answers the same queries.
//!
//! Each query is a constant here with the Rust types its answer is read
//! into, so a field Linear stops sending turns into an error naming it rather
//! than an empty value. [`IssueQuery`] says which issues to find (assigned to
//! me, open, in these teams, with these labels…) and becomes Linear's
//! `IssueFilter`; [`LinearClient::search_issues`] pages through the result.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tempest_core::config::{IssueTracker, LinearRepoConfig, LinearTicketScope, Paths};
use tempest_core::issue::images::MAX_IMAGE_BYTES;
use tempest_core::issue::linear::parse_identifier;
use tempest_core::issue::{DownloadedImages, IssueDetail, issue_slug, one_line, one_line_error};

/// Fixed URL used for Tempest's idempotent per-issue claim attachment in Linear.
pub const CLAIM_ATTACHMENT_URL: &str = "https://gotempest.net/claim";

/// How long to wait after writing a claim attachment before re-reading it to
/// confirm no competing Tempest instance overwrote it.
pub const DEFAULT_CLAIM_VERIFY_DELAY: Duration = Duration::from_secs(2);

use crate::claude::{
    self, ClaimAttachmentRead, ClaimAttachmentUpsert, ClaudeRunner, ProcessClaudeRunner,
};
use crate::credentials::{Account, Auth, ClaudeConnectionSnapshot, Credentials};
use crate::{Error, Result};
use crate::{http, ptrack};
use tempest_core::redact::{REDACTED, redact, redact_folded, redact_json_strings, redact_prompt};

/// A client for the signed-in person.
#[derive(Clone, Debug)]
pub struct LinearClient {
    auth: Auth,
    claude: Arc<dyn ClaudeRunner>,
    /// Remembers the active Claude connection snapshot when Claude reported
    /// that the Linear connector cannot create or read URL+metadata claim
    /// attachments, avoiding an extra headless Claude call on every subsequent
    /// ticket pickup until credentials change.
    claude_claim_attachments_unsupported: Arc<Mutex<Option<ClaudeConnectionSnapshot>>>,
    /// The ptrack server this client is for, whichever is connected by the
    /// time it asks. `None`: whichever is connected.
    server: Option<String>,
}

/// The signed-in person.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Viewer {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub email: String,
    pub organization: Organization,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Organization {
    pub name: String,
    pub url_key: String,
}

impl Viewer {
    pub fn account(&self) -> Account {
        Account {
            name: self.name.clone(),
            email: self.email.clone(),
            organization: self.organization.name.clone(),
            url_key: self.organization.url_key.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Named {
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct OptionalName {
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct CommentParent {
    pub id: String,
}

/// A comment on a Linear issue.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Comment {
    pub id: String,
    pub body: String,
    /// Highlighted passage referenced by an inline comment, if any.
    #[serde(default)]
    pub quoted_text: Option<String>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub resolved_at: Option<String>,
    #[serde(default)]
    pub user: Option<OptionalName>,
    #[serde(default)]
    pub external_user: Option<OptionalName>,
    #[serde(default)]
    pub bot_actor: Option<OptionalName>,
    #[serde(default)]
    pub parent: Option<CommentParent>,
}

impl Comment {
    /// Display name of whoever wrote this comment (workspace user, external
    /// synced user, or bot actor), if Linear reported one with visible text.
    pub fn author_name(&self) -> Option<&str> {
        [&self.user, &self.external_user, &self.bot_actor]
            .into_iter()
            .flatten()
            .filter_map(|actor| actor.name.as_deref().map(str::trim))
            .find(|name| !tempest_core::markdown::sanitize_terminal_text(name).trim().is_empty())
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowState {
    #[serde(default)]
    pub id: String,
    pub name: String,
    /// `triage`, `backlog`, `unstarted`, `started`, `completed` or `canceled`.
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub position: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct WorkflowStates {
    pub nodes: Vec<WorkflowState>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Team {
    #[serde(default)]
    pub id: String,
    pub key: String,
    pub name: String,
}

/// A Linear team and its configured workflow states.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeamWithStates {
    pub id: String,
    pub key: String,
    pub name: String,
    #[serde(default)]
    pub states: WorkflowStates,
}

impl TeamWithStates {
    /// Workflow states ordered along Linear's lifecycle (`triage` → `backlog` →
    /// `unstarted` → `started` → `completed` → `canceled`), then by position
    /// and name.
    pub fn sorted_states(&self) -> Vec<&WorkflowState> {
        let rank = |kind: &str| match kind {
            "triage" => 0,
            "backlog" => 1,
            "unstarted" => 2,
            "started" => 3,
            "completed" => 4,
            "canceled" => 5,
            _ => 6,
        };
        let mut states: Vec<&WorkflowState> = self.states.nodes.iter().collect();
        states.sort_by(|a, b| {
            rank(&a.kind)
                .cmp(&rank(&b.kind))
                .then_with(|| a.position.total_cmp(&b.position))
                .then_with(|| a.name.cmp(&b.name))
        });
        states
    }
}

/// Outcome of moving an issue to a named workflow state.
#[derive(Clone, Debug, PartialEq)]
pub enum StateTransition {
    /// Moved from `previous_state` to `issue.summary.state.name`.
    Moved { issue: Issue, previous_state: String },
    /// Already in the requested status; no mutation was sent.
    Unchanged { issue: Issue },
    /// Left untouched because the issue is already in a terminal workflow state
    /// (`completed` or `canceled`, e.g. Canceled or Duplicate).
    SkippedTerminal { issue: Issue },
}

/// Result of moving an archived worktree's Linear issue to Done.
#[derive(Clone, Debug, PartialEq)]
pub struct DoneTransition {
    pub transition: StateTransition,
    /// Non-fatal error if deleting Tempest's claim attachment failed.
    pub cleanup_warning: Option<String>,
}

/// What became of the attachment that marks an issue as claimed.
enum ClaimAttachmentWrite {
    /// It is there, with this ID.
    Written(String),
    /// Linear is connected through Claude, whose connector has no tool to add
    /// one with an address and metadata. Nothing was changed.
    Unsupported,
    /// The caller no longer wanted it. Nothing was changed.
    Stopped,
}

/// Outcome of verifying and claiming an "Available" issue for automatic
/// worktree creation.
#[derive(Clone, Debug, PartialEq)]
pub enum ClaimOutcome {
    /// Verified available and moved (or kept if moving to In Progress is disabled).
    Claimed {
        issue: Box<Issue>,
        /// Whether a mutation moved the issue. One that was moved without a
        /// `previous_state_id` cannot be moved back.
        moved: bool,
        /// The previous state ID, set when a mutation moved the issue so the
        /// caller can roll back if local worktree creation fails before making anything.
        previous_state_id: Option<String>,
        /// The Tempest claim attachment ID, set when a claim attachment was
        /// written so the caller can remove it on rollback.
        claim_attachment_id: Option<String>,
        /// Non-fatal error if fetching issue comments failed after claiming.
        comments_warning: Option<String>,
    },
    /// The issue is no longer in the configured "Available" status.
    NoLongerAvailable { current_state: String },
    /// Another Tempest instance overwrote the Linear claim marker before
    /// verification completed, so this instance yielded.
    ClaimedByAnother { winner_instance: Option<String> },
    /// The issue no longer exists or is no longer visible.
    NotFound,
    /// The caller no longer wanted it by the time it had been looked up.
    /// Nothing was changed.
    Stopped,
}

/// Outcome of releasing a ticket claim interrupted before its worktree launch
/// was recorded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReleaseClaimOutcome {
    /// The claim was still ours and was released (status restored if it was
    /// still in the claimed state and restorable, and/or claim attachment
    /// removed).
    Released {
        /// Whether the issue's workflow state was moved back.
        restored: bool,
        /// The name of the workflow state it was restored to, if moved back.
        restored_to: Option<String>,
        /// Non-fatal cleanup warnings (for example, the claim attachment could
        /// not be removed, or the previous state ID was unknown).
        warnings: Vec<String>,
    },
    /// The issue no longer exists, was already moved out of the claimed state
    /// without our attachment, or was claimed by another instance.
    AlreadySettled,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Labels {
    pub nodes: Vec<Named>,
    /// Whether the tracker has more than these ([`LinearClient::read_all_labels`]).
    /// Not optional in an answer: without it, these could be taken for all.
    #[serde(rename = "pageInfo")]
    pub(crate) page_info: PageInfo,
}

/// An issue as lists show it.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueSummary {
    pub id: String,
    /// `TEM-9`.
    pub identifier: String,
    /// Linear's schema has this as a float.
    pub number: f64,
    pub title: String,
    pub url: String,
    pub updated_at: String,
    /// 0 none, 1 urgent, 2 high, 3 medium, 4 low.
    #[serde(default)]
    pub priority: f64,
    pub state: WorkflowState,
    pub team: Team,
    pub assignee: Option<Named>,
    pub creator: Option<Named>,
    /// All of them on an issue that was searched for, fetched or claimed; an
    /// issue returned by a change of status has the first page.
    #[serde(default)]
    pub labels: Labels,
}

/// An issue in full.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Issue {
    #[serde(flatten)]
    pub summary: IssueSummary,
    pub description: Option<String>,
    /// The branch name Linear suggests (`me/tem-9-title`).
    pub branch_name: String,
    /// Comments on the issue (populated by [`LinearClient::issue`] and
    /// [`LinearClient::claim_issue_for_worktree`]).
    #[serde(skip)]
    pub comments: Vec<Comment>,
    /// True when the issue had more comments than Tempest fetched.
    #[serde(skip)]
    pub comments_truncated: bool,
}

/// One page of a search.
#[derive(Clone, Debug, PartialEq)]
pub struct Page<T> {
    pub nodes: Vec<T>,
    /// Pass to the next call to go on, when there is more.
    pub next: Option<String>,
}

/// Whose issues.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mine {
    /// Anyone's.
    #[default]
    Any,
    Assigned,
    UnassignedOrAssigned,
    Created,
    AssignedOrCreated,
}

/// Which issues to find. The default finds every issue the signed-in
/// person can see, most recently updated first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IssueQuery {
    pub mine: Mine,
    /// Leave out completed and canceled issues.
    pub open_only: bool,
    /// Only these workflow state types (`started`, `unstarted`…).
    pub state_types: Vec<String>,
    /// Only these workflow states, by exact name (`In Progress`…).
    pub state_names: Vec<String>,
    /// Only this workflow state, matching case-insensitively (`eqIgnoreCase`).
    pub state_name_ignore_case: Option<String>,
    /// Only these teams, by key (`TEM`).
    pub team_keys: Vec<String>,
    /// Only issues with at least one of these labels, by name.
    pub label_names: Vec<String>,
    /// Only these priorities (1 urgent … 4 low, 0 none).
    pub priorities: Vec<u8>,
    /// Only issues whose title contains this, case ignored.
    pub title_contains: Option<String>,
}

impl IssueQuery {
    /// Open issues assigned to or created by the signed-in person: what
    /// New Worktree's From Linear lists.
    pub fn open_mine() -> Self {
        Self { mine: Mine::AssignedOrCreated, open_only: true, ..Self::default() }
    }

    /// Linear's `IssueFilter` for this query.
    pub fn filter(&self) -> Value {
        let mut parts: Vec<Value> = Vec::new();
        let me = json!({ "isMe": { "eq": true } });
        match self.mine {
            Mine::Any => {}
            Mine::Assigned => parts.push(json!({ "assignee": me })),
            Mine::UnassignedOrAssigned => {
                parts.push(json!({ "or": [{ "assignee": { "null": true } }, { "assignee": me }] }))
            }
            Mine::Created => parts.push(json!({ "creator": me })),
            Mine::AssignedOrCreated => {
                parts.push(json!({ "or": [{ "assignee": me }, { "creator": me }] }))
            }
        }
        if self.open_only {
            parts.push(json!({ "state": { "type": { "nin": ["completed", "canceled"] } } }));
        }
        if !self.state_types.is_empty() {
            parts.push(json!({ "state": { "type": { "in": self.state_types } } }));
        }
        if !self.state_names.is_empty() {
            parts.push(json!({ "state": { "name": { "in": self.state_names } } }));
        }
        if let Some(name) = self.state_name_ignore_case.as_deref().filter(|s| !s.is_empty()) {
            parts.push(json!({ "state": { "name": { "eqIgnoreCase": name } } }));
        }
        if !self.team_keys.is_empty() {
            parts.push(json!({ "team": { "key": { "in": self.team_keys } } }));
        }
        if !self.label_names.is_empty() {
            parts.push(json!({ "labels": { "some": { "name": { "in": self.label_names } } } }));
        }
        if !self.priorities.is_empty() {
            parts.push(json!({ "priority": { "in": self.priorities } }));
        }
        if let Some(text) = self.title_contains.as_deref().filter(|t| !t.is_empty()) {
            parts.push(json!({ "title": { "containsIgnoreCase": text } }));
        }
        match parts.len() {
            0 => json!({}),
            1 => parts.pop().unwrap_or_default(),
            _ => json!({ "and": parts }),
        }
    }
}

/// Maximum number of comments fetched per issue (Linear returns newest first,
/// so this keeps the most recent comments).
pub(crate) const MAX_ISSUE_COMMENTS: usize = 200;
/// Comments asked for per GraphQL page.
const COMMENTS_PAGE_SIZE: u32 = 50;
/// Labels asked for per page after the first: the most either tracker gives.
const LABELS_PAGE_SIZE: u32 = 250;
/// Further pages of one issue's labels to read before giving up on it.
const MAX_LABEL_PAGES: usize = 20;

/// Labels come 50 at a time here. A search multiplies what it asks of each
/// issue, and a larger page would put 100 issues over the 10,000 points Linear
/// allows a query, so the rest are asked for by issue ([`ISSUE_LABELS_QUERY`]).
const SUMMARY_FIELDS: &str = "id identifier number title url updatedAt priority \
     state { id name type } team { id key name } assignee { name } creator { name } \
     labels { nodes { name } pageInfo { hasNextPage endCursor } }";

const ISSUE_LABELS_QUERY: &str = "query IssueLabels($id: String!, $first: Int!, $after: String) { \
     issue(id: $id) { \
       labels(first: $first, after: $after) { \
         nodes { name } pageInfo { hasNextPage endCursor } } } }";

const COMMENT_FIELDS: &str = "id body quotedText createdAt resolvedAt \
     user { name } externalUser { name } botActor { name } parent { id }";

const VIEWER_QUERY: &str = "query Viewer { viewer { id name email organization { name urlKey } } }";

const TEAMS_QUERY: &str = "query Teams($first: Int!, $after: String) { \
     teams(first: $first, after: $after) { \
       nodes { id key name } \
       pageInfo { hasNextPage endCursor } } }";

const WORKFLOW_STATES_QUERY: &str = "query WorkflowStates($first: Int!, $after: String) { \
     workflowStates(first: $first, after: $after) { \
       nodes { id name type position team { id } } \
       pageInfo { hasNextPage endCursor } } }";

fn issue_query() -> String {
    format!(
        "query Issue($id: String!) {{ issue(id: $id) {{ {SUMMARY_FIELDS} description branchName }} }}"
    )
}

fn issue_comments_query() -> String {
    format!(
        "query IssueComments($id: String!, $first: Int!, $after: String) {{ \
           issue(id: $id) {{ \
             comments(first: $first, after: $after, orderBy: createdAt) {{ \
               nodes {{ {COMMENT_FIELDS} }} \
               pageInfo {{ hasNextPage endCursor }} \
             }} \
           }} }}"
    )
}

fn issue_with_states_query() -> String {
    format!(
        "query IssueWithStates($id: String!) {{ \
           issue(id: $id) {{ \
             {SUMMARY_FIELDS} description branchName \
             team {{ id key name states(first: 100) {{ nodes {{ id name type position }} }} }} \
             attachments(first: 20) {{ nodes {{ id url metadata }} }} \
           }} }}"
    )
}

const ISSUE_ATTACHMENTS_QUERY: &str = "query IssueAttachments($id: String!) { \
     issue(id: $id) { attachments(first: 20) { nodes { id url metadata } } } }";

const ATTACHMENT_CREATE_MUTATION: &str = "mutation AttachmentCreate($input: AttachmentCreateInput!) { \
     attachmentCreate(input: $input) { success attachment { id url metadata } } }";

const ATTACHMENT_DELETE_MUTATION: &str = "mutation AttachmentDelete($id: String!) { \
     attachmentDelete(id: $id) { success } }";

fn update_issue_state_mutation() -> String {
    format!(
        "mutation IssueUpdateState($id: String!, $stateId: String!) {{ \
           issueUpdate(id: $id, input: {{ stateId: $stateId }}) {{ \
             success \
             issue {{ {SUMMARY_FIELDS} description branchName }} \
           }} }}"
    )
}

fn search_query() -> String {
    format!(
        "query Issues($filter: IssueFilter, $first: Int!, $after: String) {{ \
           issues(filter: $filter, first: $first, after: $after, orderBy: updatedAt) {{ \
             nodes {{ {SUMMARY_FIELDS} }} pageInfo {{ hasNextPage endCursor }} }} }}"
    )
}

#[derive(Deserialize)]
struct ViewerData {
    viewer: Viewer,
}

#[derive(Deserialize)]
struct IssueData {
    issue: Option<Issue>,
}

#[derive(Deserialize)]
struct IssueLabelsNode {
    labels: Labels,
}

#[derive(Deserialize)]
struct IssueLabelsData {
    issue: Option<IssueLabelsNode>,
}

#[derive(Deserialize)]
struct IssueCommentsNode {
    comments: Connection<Comment>,
}

#[derive(Deserialize)]
struct IssueCommentsData {
    issue: Option<IssueCommentsNode>,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct AttachmentNode {
    pub(crate) id: String,
    pub(crate) url: String,
    #[serde(default)]
    pub(crate) metadata: Value,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct AttachmentsConnection {
    #[serde(default)]
    nodes: Vec<AttachmentNode>,
}

pub(crate) struct IssueWithTeamStates {
    pub(crate) issue: Issue,
    pub(crate) team: TeamWithStates,
    pub(crate) attachments: Vec<AttachmentNode>,
}

#[derive(Deserialize)]
struct IssueWithTeamStatesRaw {
    issue: Option<Value>,
}

#[derive(Deserialize)]
struct IssueAttachmentsNode {
    #[serde(default)]
    attachments: AttachmentsConnection,
}

#[derive(Deserialize)]
struct IssueAttachmentsData {
    issue: Option<IssueAttachmentsNode>,
}

#[derive(Deserialize)]
struct AttachmentCreatePayload {
    success: bool,
    attachment: Option<AttachmentNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AttachmentCreateData {
    attachment_create: AttachmentCreatePayload,
}

#[derive(Deserialize)]
struct AttachmentDeletePayload {
    success: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AttachmentDeleteData {
    attachment_delete: AttachmentDeletePayload,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssueUpdatePayload {
    success: bool,
    issue: Option<Issue>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssueUpdateData {
    issue_update: IssueUpdatePayload,
}

#[derive(Deserialize)]
struct TeamsData {
    teams: Connection<Team>,
}

#[derive(Deserialize)]
struct TeamIdRef {
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkflowStateNode {
    #[serde(flatten)]
    state: WorkflowState,
    team: TeamIdRef,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkflowStatesData {
    workflow_states: Connection<WorkflowStateNode>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Connection<T> {
    nodes: Vec<T>,
    page_info: PageInfo,
}

#[derive(Deserialize)]
struct IssuesData {
    issues: Connection<IssueSummary>,
}

/// What a GraphQL answer says, if not its data.
pub(crate) enum Answer {
    Data(Value),
    /// The tracker did not accept who was asking.
    Refused(String),
    /// Whoever is asking may not do that.
    Forbidden(String),
    Failed(Error),
}

impl Answer {
    /// This answer without the secret it was asked with, should the server
    /// have repeated it: what went wrong is shown to people and logged. That
    /// goes for the data too, as Tempest's own errors and warnings quote it
    /// (an issue's identifier, a team's statuses).
    fn without_secret(self, authorization: &str) -> Self {
        let Some(secret) = secret_of(authorization) else {
            return self;
        };
        let (lower, upper) = (secret.to_lowercase(), secret.to_uppercase());
        let clean = |text: &str| redact(text, [secret, &lower, &upper]);
        match self {
            Answer::Data(mut data) => {
                redact_json_strings(&mut data, &clean);
                Answer::Data(data)
            }
            Answer::Refused(text) => Answer::Refused(clean(&text)),
            Answer::Forbidden(text) => Answer::Forbidden(clean(&text)),
            Answer::Failed(Error::Api(tracker, text)) => {
                Answer::Failed(Error::Api(tracker, clean(&text)))
            }
            // Worded by Tempest, with nothing of the answer in it.
            Answer::Failed(error) => Answer::Failed(error),
        }
    }
}

/// The secret part of an `Authorization` header, if it is long enough to be
/// taken out of text: no key is this short, and one that was could be a word
/// of the text (a message is also read for what went wrong).
fn secret_of(authorization: &str) -> Option<&str> {
    let secret = authorization.strip_prefix("Bearer ").unwrap_or(authorization);
    (secret.len() >= 8).then_some(secret)
}

/// The secret part of a kept `Authorization` header for cleaning saved text
/// (which is never parsed for error phrases like `"not found"`), so shorter
/// self-hosted ptrack keys are redacted too. `redact` already disables fuzzy
/// matching across line breaks and escape sequences below 8 characters.
fn saved_secret_of(authorization: &str) -> Option<&str> {
    let secret = authorization.strip_prefix("Bearer ").unwrap_or(authorization).trim();
    (!secret.is_empty()).then_some(secret)
}

fn read_answer(tracker: IssueTracker, reply: &http::Reply) -> Answer {
    let Some(json) = reply.json() else {
        return Answer::Failed(Error::Network(
            tracker,
            format!("{tracker} answered HTTP {} with something other than JSON", reply.status),
        ));
    };
    if let Some(error) = json["errors"].as_array().and_then(|errors| errors.first()) {
        let message = error["message"].as_str().unwrap_or("unknown error").to_owned();
        let code = error["extensions"]["code"].as_str().unwrap_or_default();
        if reply.status == 401 || code == "AUTHENTICATION_ERROR" {
            return Answer::Refused(message);
        }
        if reply.status == 403 || code == "FORBIDDEN" {
            return Answer::Forbidden(message);
        }
        return Answer::Failed(Error::Api(tracker, message));
    }
    if reply.status == 401 {
        return Answer::Refused(format!("HTTP {}", reply.status));
    }
    match json.get("data") {
        Some(data) if !data.is_null() => Answer::Data(data.clone()),
        _ => Answer::Failed(Error::Api(tracker, format!("HTTP {} and no data", reply.status))),
    }
}

impl LinearClient {
    pub fn new(auth: Auth) -> Self {
        Self::with_claude_runner(auth, Arc::new(ProcessClaudeRunner::from_env()))
    }

    /// A client with a custom [`ClaudeRunner`] (used by tests to avoid running
    /// the real `claude` CLI).
    pub fn with_claude_runner(auth: Auth, claude: Arc<dyn ClaudeRunner>) -> Self {
        Self {
            auth,
            claude,
            claude_claim_attachments_unsupported: Arc::new(Mutex::new(None)),
            server: None,
        }
    }

    /// This client, for the ptrack server connected now and no other. For work
    /// that takes several requests: another server can have an issue with the
    /// same identifier, or an imported one with the same UUID, and Tempest can
    /// be connected to it in between.
    pub fn on_connected_server(&self) -> Result<Self> {
        let mut client = self.clone();
        if self.tracker() == IssueTracker::Ptrack && self.server.is_none() {
            client.server = self.auth.current()?.server_address().map(str::to_owned);
        }
        Ok(client)
    }

    /// This client, for the ptrack server in an issue's address and no other.
    pub fn on_server_of(&self, issue_url: &str) -> Self {
        let mut client = self.clone();
        if self.tracker() == IssueTracker::Ptrack
            && let Some(server) = tempest_core::issue::url_workspace(self.tracker(), issue_url)
        {
            client.server = Some(server);
        }
        client
    }

    fn is_claude_claim_attachments_unsupported(&self, snapshot: &ClaudeConnectionSnapshot) -> bool {
        if snapshot.store_revision.is_none() {
            return false;
        }
        let guard = self
            .claude_claim_attachments_unsupported
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.as_ref() == Some(snapshot)
    }

    /// Record `snapshot` as lacking claim-attachment support if the active
    /// connection still matches `snapshot`. Returns `false` when the active
    /// connection changed while the Claude call was in flight.
    fn mark_claude_claim_attachments_unsupported(
        &self,
        snapshot: ClaudeConnectionSnapshot,
    ) -> bool {
        if self.auth.claude_connection_snapshot().ok().flatten().as_ref() != Some(&snapshot) {
            return false;
        }
        if snapshot.store_revision.is_some() {
            let mut guard = self
                .claude_claim_attachments_unsupported
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *guard = Some(snapshot);
        }
        true
    }

    /// The signed-in person's kept sign-in, against Linear itself.
    pub fn from_env() -> Self {
        Self::from_paths(&Paths::from_env())
    }

    /// The signed-in person's kept sign-in using `paths` for lock files and
    /// `config.json`.
    pub fn from_paths(paths: &Paths) -> Self {
        Self::with_claude_runner(
            Auth::from_paths(paths),
            Arc::new(ProcessClaudeRunner::new(paths.clone())),
        )
    }

    /// The ptrack sign-in kept in this channel's Keychain item.
    pub fn ptrack_from_paths(paths: &Paths) -> Self {
        Self::with_claude_runner(
            Auth::ptrack_from_paths(paths),
            Arc::new(ProcessClaudeRunner::new(paths.clone())),
        )
    }

    pub fn auth(&self) -> &Auth {
        &self.auth
    }

    /// Which tracker this is a client of.
    pub fn tracker(&self) -> IssueTracker {
        self.auth.tracker()
    }

    /// `text` without the key kept for this tracker. Answers are cleaned as
    /// they come; this is for what Tempest saved itself before they were,
    /// such as the identifier of an issue a worktree was linked to then.
    /// Also where it was put in small letters (as the workspace of an address
    /// is) or in capital letters (as a normalized identifier is). Reads the
    /// sign-in as kept, never refreshing it. When it cannot be read, or there
    /// is none any more, nothing of `text` is left but an identifier alone
    /// (`TEM-9`), as the key could be in anything else.
    pub fn without_secret(&self, text: &str) -> String {
        let Ok(kept) = self.auth.kept() else {
            return if parse_identifier(text).is_some() { text } else { REDACTED }.to_owned();
        };
        Self::without_secret_with_credentials(text, kept.as_ref())
    }

    /// As [`Self::without_secret`], using an already-read sign-in snapshot so
    /// a concurrent reconnect cannot pair an earlier address with another key.
    pub(crate) fn without_secret_with_credentials(
        text: &str,
        kept: Option<&Credentials>,
    ) -> String {
        let Some(kept) = kept else {
            return if parse_identifier(text).is_some() { text } else { REDACTED }.to_owned();
        };
        match saved_secret_of(&kept.authorization()) {
            Some(secret) => redact(text, [secret, &secret.to_lowercase(), &secret.to_uppercase()]),
            None => text.to_owned(),
        }
    }

    /// As [`Self::without_secret`], for text that was already folded to one
    /// line (`one_line`) before being saved, so a key split over a line break
    /// now has a space in the middle.
    pub fn without_secret_folded(&self, text: &str) -> String {
        let Ok(Some(kept)) = self.auth.kept() else {
            return if parse_identifier(text).is_some() { text } else { REDACTED }.to_owned();
        };
        match saved_secret_of(&kept.authorization()) {
            Some(secret) => {
                redact_folded(text, [secret, &secret.to_lowercase(), &secret.to_uppercase()])
            }
            None => text.to_owned(),
        }
    }

    /// `text` with only the kept key taken out (as is, lowercase, uppercase).
    /// Unlike [`Self::without_secret`], leaves unrelated error text intact when
    /// signed out or when the Keychain cannot be read.
    pub fn redact_kept_secret(&self, text: &str) -> String {
        let Ok(Some(kept)) = self.auth.kept() else {
            return text.to_owned();
        };
        match saved_secret_of(&kept.authorization()) {
            Some(secret) => redact(text, [secret, &secret.to_lowercase(), &secret.to_uppercase()]),
            None => text.to_owned(),
        }
    }

    /// As [`Self::redact_kept_secret`], also bridging spaces from `one_line`
    /// where a line break used to be inside the key.
    pub fn redact_kept_secret_folded(&self, text: &str) -> String {
        let Ok(Some(kept)) = self.auth.kept() else {
            return text.to_owned();
        };
        match saved_secret_of(&kept.authorization()) {
            Some(secret) => {
                redact_folded(text, [secret, &secret.to_lowercase(), &secret.to_uppercase()])
            }
            None => text.to_owned(),
        }
    }

    /// As [`Self::redact_kept_secret`], also bridging spaces from `one_line`
    /// and Markdown blockquote markers (`> `) after line breaks in a saved
    /// agent prompt.
    pub fn redact_kept_secret_prompt(&self, text: &str) -> String {
        let Ok(Some(kept)) = self.auth.kept() else {
            return text.to_owned();
        };
        match saved_secret_of(&kept.authorization()) {
            Some(secret) => {
                redact_prompt(text, [secret, &secret.to_lowercase(), &secret.to_uppercase()])
            }
            None => text.to_owned(),
        }
    }

    /// Whether a worktree's name has the key kept for this tracker in it, or a
    /// piece of it: a name can be made from an issue's identifier and title
    /// ([`IssueDetail::worktree_name`]), in small letters and cut off. Also when
    /// the sign-in cannot be read, or there is none any more.
    pub fn is_secret_in_name(&self, name: &str) -> bool {
        /// How much of the key gives it away. Its start is the same for all.
        const PIECE: usize = 12;
        let Ok(Some(kept)) = self.auth.kept() else {
            return true;
        };
        let authorization = kept.authorization();
        let secret = saved_secret_of(&authorization).filter(|s| s.len() >= 4).unwrap_or_default();
        let (name, secret) = (issue_slug(name, usize::MAX), issue_slug(secret, usize::MAX));
        // Both are ASCII alone.
        let mut pieces = secret.as_bytes().windows(PIECE.min(secret.len()).max(1));
        pieces.any(|piece| name.as_bytes().windows(piece.len()).any(|part| part == piece))
    }

    fn api_error(&self, text: impl Into<String>) -> Error {
        Error::Api(self.tracker(), text.into())
    }

    fn forbidden(&self, message: &str) -> Error {
        let tracker = self.tracker();
        let hint = match tracker {
            IssueTracker::Linear => {
                "If Tempest was connected read-only, reconnect in Settings → Linear."
            }
            IssueTracker::Ptrack => "Connect with another key in Settings → ptrack.",
        };
        self.api_error(format!("{tracker} refused this action ({message}). {hint}"))
    }

    fn unreadable(&self, error: serde_json::Error) -> Error {
        self.api_error(format!("an answer Tempest could not read: {error}"))
    }

    fn no_such_issue(&self, id: &str) -> Error {
        self.api_error(format!("No {} issue {} found.", self.tracker(), one_line(id)))
    }

    /// Returns `Ok(Some(mcp_server))` when connected through Claude Code,
    /// `Ok(None)` when connected directly to Linear's GraphQL API, or `Err`
    /// when not connected or credentials cannot be loaded.
    fn claude_mode(&self) -> Result<Option<Option<String>>> {
        match self.auth.current()? {
            Credentials::Claude { mcp_server } => {
                let validated = claude::validate_stored_mcp_server(mcp_server.as_deref())?;
                Ok(Some(validated))
            }
            Credentials::OAuth { .. } | Credentials::ApiKey { .. } | Credentials::Ptrack { .. } => {
                Ok(None)
            }
        }
    }

    /// Send a query with these credentials, refreshing once if Linear
    /// refuses them. Refreshing can take a while, so `stopped` is asked right
    /// before each time the query goes out. If it says so, there is no answer.
    fn send(
        &self,
        credentials: Credentials,
        body: &Value,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Option<Value>> {
        if matches!(credentials, Credentials::Claude { .. }) {
            return Err(self.api_error(
                "Direct Linear GraphQL queries are not available while connected via Claude.",
            ));
        }
        let mut credentials = credentials;
        for attempt in 0..2 {
            if stopped() {
                return Ok(None);
            }
            match self.ask(&credentials, body)? {
                Answer::Data(data) => return Ok(Some(data)),
                Answer::Failed(error) => return Err(error),
                Answer::Forbidden(message) => return Err(self.forbidden(&message)),
                Answer::Refused(detail) if attempt == 0 => {
                    credentials = self.auth.after_refusal(&credentials, &detail)?;
                }
                Answer::Refused(detail) => {
                    return Err(Error::SignInExpired(self.tracker(), detail));
                }
            }
        }
        unreachable!("the loop returns on its second pass")
    }

    /// One request with `credentials`, which for ptrack also say where to:
    /// a key only ever goes to the server it was given for.
    pub(crate) fn ask(&self, credentials: &Credentials, body: &Value) -> Result<Answer> {
        let server = credentials.server_address();
        let url = match server {
            Some(address) => ptrack::api_url(address),
            None => self.auth.endpoints().api.clone(),
        };
        let authorization = credentials.authorization();
        let reply = http::post_json(self.tracker(), &url, Some(&authorization), body)?;
        let mut answer = read_answer(self.tracker(), &reply).without_secret(&authorization);
        if let (Some(address), Answer::Data(data)) = (server, &mut answer) {
            ptrack::set_issue_urls(data, address);
        }
        Ok(answer)
    }

    /// The sign-in to ask with now, which for ptrack is only one for the
    /// server this client is for.
    fn credentials(&self) -> Result<Credentials> {
        let credentials = self.auth.current()?;
        if let Some(server) = &self.server
            && credentials.server_address() != Some(server)
        {
            return Err(self.api_error(format!(
                "Tempest is now connected to {}, and this issue is on {server}.",
                credentials.server_address().unwrap_or("another tracker")
            )));
        }
        Ok(credentials)
    }

    /// Run a query and read its `data` into `T`.
    pub fn query<T: DeserializeOwned>(&self, query: &str, variables: Value) -> Result<T> {
        let answer = self.query_unless(query, variables, &|| false)?;
        Ok(answer.expect("nothing stops this query"))
    }

    /// [`query`](Self::query), or `None` if `stopped` says so once the sign-in
    /// is ready and the query is about to be sent.
    fn query_unless<T: DeserializeOwned>(
        &self,
        query: &str,
        variables: Value,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Option<T>> {
        let body = json!({ "query": query, "variables": variables });
        let Some(data) = self.send(self.credentials()?, &body, stopped)? else {
            return Ok(None);
        };
        serde_json::from_value(data).map(Some).map_err(|error| self.unreadable(error))
    }

    /// The signed-in person.
    pub fn viewer(&self) -> Result<Viewer> {
        if let Some(mcp_server) = self.claude_mode()? {
            return claude::viewer(&*self.claude, mcp_server.as_deref());
        }
        self.query::<ViewerData>(VIEWER_QUERY, json!({})).map(|data| data.viewer)
    }

    /// Who `credentials` belong to, before they are kept: checks a pasted
    /// key, a new sign-in, or Claude's Linear connector. A refusal is not refreshed.
    pub fn viewer_for(&self, credentials: &Credentials) -> Result<Viewer> {
        if let Credentials::Claude { mcp_server } = credentials {
            return claude::viewer(&*self.claude, mcp_server.as_deref());
        }
        self.query_unkept::<ViewerData>(credentials, VIEWER_QUERY, json!({}))
            .map(|data| data.viewer)
    }

    /// Run a query with credentials that are not kept yet.
    pub(crate) fn query_unkept<T: DeserializeOwned>(
        &self,
        credentials: &Credentials,
        query: &str,
        variables: Value,
    ) -> Result<T> {
        match self.ask(credentials, &json!({ "query": query, "variables": variables }))? {
            Answer::Data(data) => {
                serde_json::from_value(data).map_err(|error| self.unreadable(error))
            }
            Answer::Refused(detail) => Err(Error::SignInExpired(self.tracker(), detail)),
            Answer::Forbidden(message) => Err(self.forbidden(&message)),
            Answer::Failed(error) => Err(error),
        }
    }

    /// One issue by identifier (`TEM-9`) or ID, including its comments loaded
    /// best-effort; `None` if there is none the signed-in person can see.
    ///
    /// Comments are fetched in a separate query so a comment error or timeout
    /// never disguises an existing issue as missing or blocks worktree creation.
    pub fn issue(&self, id: &str) -> Result<Option<Issue>> {
        Ok(self.issue_and_warning(id)?.map(|(issue, _)| issue))
    }

    /// [`Self::issue`], and what went wrong if its comments could not all be
    /// loaded.
    pub fn issue_and_warning(&self, id: &str) -> Result<Option<(Issue, Option<String>)>> {
        let client = self.on_connected_server()?;
        let fetched = if let Some(mcp_server) = client.claude_mode()? {
            claude::issue_without_comments(&*client.claude, mcp_server.as_deref(), id)?
        } else {
            match client.query::<IssueData>(&issue_query(), json!({ "id": id })) {
                Ok(data) => data.issue,
                // An unknown issue is answered with an error, not null.
                Err(Error::Api(_, message))
                    if message.to_ascii_lowercase().contains("not found") =>
                {
                    None
                }
                Err(error) => return Err(error),
            }
        };
        match fetched {
            Some(mut issue) => {
                client.read_all_labels(&mut issue.summary)?;
                let (comments, comments_truncated, warning) =
                    client.load_comments_best_effort(&issue.summary.id, &issue.summary.identifier);
                issue.comments = comments;
                issue.comments_truncated = comments_truncated;
                Ok(Some((issue, warning)))
            }
            None => Ok(None),
        }
    }

    /// Read the labels of `issue` that did not come with it. What may be done
    /// with an issue can depend on any one of them, so if some cannot be read
    /// that is an error, never a shorter list.
    fn read_all_labels(&self, issue: &mut IssueSummary) -> Result<()> {
        let mut cursors = HashSet::new();
        while issue.labels.page_info.has_next_page {
            // Without a new cursor this would read the same labels again.
            let after = match issue.labels.page_info.end_cursor.take() {
                Some(cursor)
                    if cursors.len() < MAX_LABEL_PAGES && cursors.insert(cursor.clone()) =>
                {
                    cursor
                }
                _ => {
                    return Err(self.api_error(format!(
                        "Could not read all the labels of {}.",
                        one_line(&issue.identifier)
                    )));
                }
            };
            let data: IssueLabelsData = self.query(
                ISSUE_LABELS_QUERY,
                json!({ "id": issue.id, "first": LABELS_PAGE_SIZE, "after": after }),
            )?;
            let Some(rest) = data.issue.map(|issue| issue.labels) else {
                return Err(self.no_such_issue(&issue.identifier));
            };
            issue.labels.nodes.extend(rest.nodes);
            issue.labels.page_info = rest.page_info;
        }
        Ok(())
    }

    /// Fetch comments for one issue by identifier or ID (up to
    /// [`MAX_ISSUE_COMMENTS`], newest pages first as Linear orders them).
    /// Returns `(comments, truncated)`.
    pub fn issue_comments(&self, id: &str) -> Result<(Vec<Comment>, bool)> {
        let client = self.on_connected_server()?;
        if let Some(mcp_server) = client.claude_mode()? {
            return claude::issue_comments(&*client.claude, mcp_server.as_deref(), id);
        }
        let mut comments = Vec::new();
        let truncated = client.fetch_comments_from(id, None, &mut comments)?;
        Ok((comments, truncated))
    }

    fn fetch_comments_from(
        &self,
        id: &str,
        mut after: Option<String>,
        comments: &mut Vec<Comment>,
    ) -> Result<bool> {
        let mut seen_cursors: HashSet<String> = HashSet::new();
        if let Some(cursor) = &after {
            seen_cursors.insert(cursor.clone());
        }
        let mut seen_ids: HashSet<String> = comments
            .iter()
            .filter_map(|c| {
                let cid = c.id.trim();
                (!cid.is_empty()).then(|| cid.to_owned())
            })
            .collect();

        loop {
            let remaining = MAX_ISSUE_COMMENTS.saturating_sub(comments.len());
            if remaining == 0 {
                return Ok(true);
            }
            let page_size = (remaining as u32).min(COMMENTS_PAGE_SIZE);
            let data: IssueCommentsData = self.query(
                &issue_comments_query(),
                json!({ "id": id, "first": page_size, "after": after }),
            )?;
            let Some(conn) = data.issue.map(|i| i.comments) else {
                return Err(self.api_error(format!(
                    "{} did not return issue {id} while loading comments.",
                    self.tracker()
                )));
            };

            let mut added = 0usize;
            let mut overflowed = false;
            for node in conn.nodes {
                let cid = node.id.trim();
                if !cid.is_empty() && !seen_ids.insert(cid.to_owned()) {
                    continue;
                }
                if comments.len() >= MAX_ISSUE_COMMENTS {
                    overflowed = true;
                    break;
                }
                comments.push(node);
                added += 1;
            }
            if overflowed {
                return Ok(true);
            }
            if !conn.page_info.has_next_page {
                return Ok(false);
            }
            if comments.len() >= MAX_ISSUE_COMMENTS || added == 0 {
                return Ok(true);
            }
            match conn.page_info.end_cursor {
                Some(cursor) if seen_cursors.insert(cursor.clone()) => after = Some(cursor),
                _ => return Ok(true),
            }
        }
    }

    fn load_comments_best_effort(
        &self,
        issue_id: &str,
        identifier: &str,
    ) -> (Vec<Comment>, bool, Option<String>) {
        let label = one_line(identifier);
        if let Ok(Some(mcp_server)) = self.claude_mode() {
            return match claude::issue_comments(&*self.claude, mcp_server.as_deref(), identifier) {
                Ok((comments, truncated)) => (comments, truncated, None),
                Err(err) => (
                    Vec::new(),
                    false,
                    Some(format!(
                        "Could not fetch comments for Linear issue {label}: {}",
                        one_line_error(&err)
                    )),
                ),
            };
        }
        let tracker = self.tracker();
        let mut comments = Vec::new();
        match self.fetch_comments_from(issue_id, None, &mut comments) {
            Ok(truncated) => (comments, truncated, None),
            Err(err) => {
                if comments.is_empty() {
                    (
                        comments,
                        false,
                        Some(format!(
                            "Could not fetch comments for {tracker} issue {label}: {}",
                            one_line_error(&err)
                        )),
                    )
                } else {
                    (
                        comments,
                        true,
                        Some(format!(
                            "Could not fetch all comments for {tracker} issue {label}: {}",
                            one_line_error(&err)
                        )),
                    )
                }
            }
        }
    }

    /// The images in an issue's description and comments that the tracker
    /// keeps, or why one could not be had. Images elsewhere on the web are left
    /// out: their addresses are in the text and need no sign-in, and Tempest
    /// does not fetch whatever address an issue names.
    pub fn download_images(&self, issue: &IssueDetail) -> DownloadedImages {
        let client = self.on_server_of(&issue.url);
        let images: Vec<_> = issue
            .images()
            .into_iter()
            .filter_map(|image| Some((client.file_address(&image.url)?, image)))
            .collect();
        if images.is_empty() {
            return DownloadedImages::default();
        }
        let started = Instant::now();
        let mut credentials = client.credentials();
        DownloadedImages::fetch(started, images, |address| {
            let credentials = credentials.as_mut().map_err(|error| error.to_string())?;
            client.download(credentials, address).map_err(|error| error.to_string())
        })
    }

    /// Where to download a file the tracker keeps, from its address in an
    /// issue. `None` for any other address: the sign-in goes along.
    fn file_address(&self, url: &str) -> Option<String> {
        match self.tracker() {
            IssueTracker::Linear => {
                let path = url.strip_prefix(self.auth.endpoints().files.as_str())?;
                path.starts_with('/').then(|| url.to_owned())
            }
            IssueTracker::Ptrack => ptrack::image_url(self.server.as_deref()?, url),
        }
    }

    /// One file, refreshing the sign-in once if it is refused. Connected
    /// through Claude there is none to send, and Linear's connector signs the
    /// address instead, for a few minutes.
    fn download(&self, credentials: &mut Credentials, address: &str) -> Result<Vec<u8>> {
        for attempt in 0..2 {
            let authorization = Some(credentials.authorization()).filter(|text| !text.is_empty());
            let (status, data) =
                http::get_file(self.tracker(), address, authorization.as_deref(), MAX_IMAGE_BYTES)?;
            match status {
                200 => return Ok(data),
                401 if attempt == 0 && authorization.is_some() => {
                    *credentials = self.auth.after_refusal(credentials, "HTTP 401")?;
                }
                status => return Err(self.api_error(format!("HTTP {status}"))),
            }
        }
        unreachable!("the loop returns on its second pass")
    }

    /// One page (`first` at most 250) of the issues `query` finds, after
    /// the page `after` ended.
    pub fn search_issues(
        &self,
        query: &IssueQuery,
        first: u32,
        after: Option<&str>,
    ) -> Result<Page<IssueSummary>> {
        let client = self.on_connected_server()?;
        if let Some(mcp_server) = client.claude_mode()? {
            return claude::search_issues(
                &*client.claude,
                mcp_server.as_deref(),
                query,
                first,
                after,
            );
        }
        let variables =
            json!({ "filter": query.filter(), "first": first.clamp(1, 250), "after": after });
        let mut data: IssuesData = client.query(&search_query(), variables)?;
        for issue in &mut data.issues.nodes {
            client.read_all_labels(issue)?;
        }
        let next =
            data.issues.page_info.has_next_page.then_some(()).and(data.issues.page_info.end_cursor);
        Ok(Page { nodes: data.issues.nodes, next })
    }

    /// All Linear teams visible to the signed-in person, with each team's
    /// workflow states. Fetches teams and workflow states in separate flat
    /// paginated queries to stay well below Linear's 10,000-point per-query
    /// complexity limit.
    pub fn list_teams(&self) -> Result<Vec<TeamWithStates>> {
        if let Some(mcp_server) = self.claude_mode()? {
            return claude::list_teams(&*self.claude, mcp_server.as_deref());
        }
        let mut teams: Vec<TeamWithStates> = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let data: TeamsData =
                self.query(TEAMS_QUERY, json!({ "first": 50, "after": after }))?;
            teams.extend(data.teams.nodes.into_iter().map(|team| TeamWithStates {
                id: team.id,
                key: team.key,
                name: team.name,
                states: WorkflowStates::default(),
            }));
            if data.teams.page_info.has_next_page
                && let Some(cursor) = data.teams.page_info.end_cursor
                && teams.len() < 500
            {
                after = Some(cursor);
            } else {
                break;
            }
        }

        let mut by_id: std::collections::HashMap<String, usize> =
            teams.iter().enumerate().map(|(idx, team)| (team.id.clone(), idx)).collect();
        let mut state_after: Option<String> = None;
        let mut total_states = 0usize;
        loop {
            let data: WorkflowStatesData =
                self.query(WORKFLOW_STATES_QUERY, json!({ "first": 100, "after": state_after }))?;
            total_states += data.workflow_states.nodes.len();
            for node in data.workflow_states.nodes {
                if let Some(&idx) = by_id.get(&node.team.id) {
                    teams[idx].states.nodes.push(node.state);
                }
            }
            if data.workflow_states.page_info.has_next_page
                && let Some(cursor) = data.workflow_states.page_info.end_cursor
                && total_states < 5_000
            {
                state_after = Some(cursor);
            } else {
                break;
            }
        }
        by_id.clear();
        teams.sort_by(|a, b| a.key.cmp(&b.key).then_with(|| a.name.cmp(&b.name)));
        Ok(teams)
    }

    /// Fetch one issue along with its team's workflow states.
    fn issue_with_team_states(&self, id: &str) -> Result<Option<IssueWithTeamStates>> {
        if let Some(mcp_server) = self.claude_mode()? {
            return claude::issue_with_team_states(&*self.claude, mcp_server.as_deref(), id);
        }
        match self.query::<IssueWithTeamStatesRaw>(&issue_with_states_query(), json!({ "id": id }))
        {
            Ok(data) => match data.issue {
                Some(raw) => {
                    let team: TeamWithStates = serde_json::from_value(raw["team"].clone())
                        .map_err(|error| self.unreadable(error))?;
                    let attachments: AttachmentsConnection = raw
                        .get("attachments")
                        .and_then(|v| serde_json::from_value(v.clone()).ok())
                        .unwrap_or_default();
                    let issue: Issue =
                        serde_json::from_value(raw).map_err(|error| self.unreadable(error))?;
                    Ok(Some(IssueWithTeamStates { issue, team, attachments: attachments.nodes }))
                }
                None => Ok(None),
            },
            Err(Error::Api(_, message)) if message.to_ascii_lowercase().contains("not found") => {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// Move an issue to a specific workflow state ID belonging to its team.
    pub fn update_issue_state(&self, issue_id: &str, state_id: &str) -> Result<Issue> {
        self.update_issue_state_expecting(issue_id, state_id, None)
    }

    fn update_issue_state_expecting(
        &self,
        issue_id: &str,
        state_id: &str,
        expected_state_name: Option<&str>,
    ) -> Result<Issue> {
        let updated =
            self.update_issue_state_unless(issue_id, state_id, expected_state_name, &|| false)?;
        Ok(updated.expect("nothing stops this update"))
    }

    /// Move an issue, or answer `None` if `stopped` says so right before the
    /// request to move it is sent.
    fn update_issue_state_unless(
        &self,
        issue_id: &str,
        state_id: &str,
        expected_state_name: Option<&str>,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Option<Issue>> {
        if let Some(mcp_server) = self.claude_mode()? {
            // Asked again once Claude is about to be started. An error in getting
            // ready for that would have the claim rolled back.
            if stopped() {
                return Ok(None);
            }
            return claude::update_issue_state_unless(
                &*self.claude,
                mcp_server.as_deref(),
                issue_id,
                state_id,
                expected_state_name,
                stopped,
            );
        }
        let Some(data) = self.query_unless::<IssueUpdateData>(
            &update_issue_state_mutation(),
            json!({ "id": issue_id, "stateId": state_id }),
            stopped,
        )?
        else {
            return Ok(None);
        };
        if !data.issue_update.success {
            return Err(
                self.api_error(format!("{} did not update the issue status.", self.tracker()))
            );
        }
        data.issue_update.issue.map(Some).ok_or_else(|| {
            self.api_error(format!(
                "{} updated the issue but returned no issue data.",
                self.tracker()
            ))
        })
    }

    /// Create or replace Tempest's idempotent per-issue claim attachment,
    /// unless `stopped` says so right before the request for it is sent.
    fn upsert_claim_attachment(
        &self,
        issue_id: &str,
        instance_id: &str,
        claim_id: &str,
        stopped: &dyn Fn() -> bool,
    ) -> Result<ClaimAttachmentWrite> {
        if let Some(snapshot) = self.auth.claude_connection_snapshot()? {
            if self.is_claude_claim_attachments_unsupported(&snapshot) {
                return Ok(ClaimAttachmentWrite::Unsupported);
            }
            // Asked again once Claude is about to be started, as for the status.
            if stopped() {
                return Ok(ClaimAttachmentWrite::Stopped);
            }
            return match claude::upsert_claim_attachment(
                &*self.claude,
                snapshot.mcp_server.as_deref(),
                issue_id,
                instance_id,
                claim_id,
                stopped,
            )? {
                ClaimAttachmentUpsert::Created(id) => Ok(ClaimAttachmentWrite::Written(id)),
                ClaimAttachmentUpsert::Stopped => Ok(ClaimAttachmentWrite::Stopped),
                ClaimAttachmentUpsert::Unsupported => {
                    if !self.mark_claude_claim_attachments_unsupported(snapshot) {
                        return Err(self.api_error(
                            "Linear connection changed while claiming the issue; retry with the current connection.",
                        ));
                    }
                    Ok(ClaimAttachmentWrite::Unsupported)
                }
                ClaimAttachmentUpsert::UnsupportedWithId(id) => {
                    // Contradictory reply: never cache unsupported, and only
                    // delete `id` after confirming it is actually Tempest's
                    // claim attachment (`CLAIM_ATTACHMENT_URL`) on this issue so
                    // an unrelated attachment can never be deleted by mistake.
                    let is_verified_claim = matches!(
                        claude::read_claim_attachment(
                            &*self.claude,
                            snapshot.mcp_server.as_deref(),
                            issue_id,
                        ),
                        Ok(ClaimAttachmentRead::Supported(Some(att))) if att.id == id
                    );
                    if !is_verified_claim {
                        return Err(Error::Api(
                            self.tracker(),
                            format!(
                                "Claude reported claim attachments are unsupported but returned unverified attachment ID {id}; left untouched."
                            ),
                        ));
                    }
                    if let Err(del_err) = claude::delete_attachment(
                        &*self.claude,
                        snapshot.mcp_server.as_deref(),
                        &id,
                    ) {
                        return Err(Error::Api(
                            self.tracker(),
                            format!(
                                "Claude reported claim attachments are unsupported but returned attachment ID {id}; cleanup failed ({del_err})."
                            ),
                        ));
                    }
                    Err(Error::Api(
                        self.tracker(),
                        format!(
                            "Claude reported claim attachments are unsupported but returned attachment ID {id} (removed)."
                        ),
                    ))
                }
            };
        }
        let short_instance: String = instance_id.chars().take(8).collect();
        let input = json!({
            "issueId": issue_id,
            "url": CLAIM_ATTACHMENT_URL,
            "title": "Tempest",
            "subtitle": format!("Claimed by Tempest ({short_instance})"),
            "metadata": {
                "claimId": claim_id,
                "instanceId": instance_id,
            }
        });
        let Some(data) = self.query_unless::<AttachmentCreateData>(
            ATTACHMENT_CREATE_MUTATION,
            json!({ "input": input }),
            stopped,
        )?
        else {
            return Ok(ClaimAttachmentWrite::Stopped);
        };
        if !data.attachment_create.success {
            return Err(self.api_error(format!(
                "{} did not save the Tempest claim attachment.",
                self.tracker()
            )));
        }
        data.attachment_create.attachment.map(|a| ClaimAttachmentWrite::Written(a.id)).ok_or_else(
            || {
                self.api_error(format!(
                    "{} saved the claim attachment without an ID.",
                    self.tracker()
                ))
            },
        )
    }

    /// Delete an attachment by ID.
    pub fn delete_attachment(&self, attachment_id: &str) -> Result<()> {
        if let Some(mcp_server) = self.claude_mode()? {
            return claude::delete_attachment(&*self.claude, mcp_server.as_deref(), attachment_id);
        }
        let data: AttachmentDeleteData =
            self.query(ATTACHMENT_DELETE_MUTATION, json!({ "id": attachment_id }))?;
        if !data.attachment_delete.success {
            return Err(self.api_error(format!(
                "{} did not delete the Tempest claim attachment.",
                self.tracker()
            )));
        }
        Ok(())
    }

    /// Read Tempest's claim attachment on `issue_id`, if present.
    fn read_claim_attachment(&self, issue_id: &str) -> Result<ClaimAttachmentRead> {
        if let Some(snapshot) = self.auth.claude_connection_snapshot()? {
            let result = claude::read_claim_attachment(
                &*self.claude,
                snapshot.mcp_server.as_deref(),
                issue_id,
            )?;
            if matches!(result, ClaimAttachmentRead::Unsupported) {
                self.mark_claude_claim_attachments_unsupported(snapshot);
            }
            return Ok(result);
        }
        let data: IssueAttachmentsData =
            self.query(ISSUE_ATTACHMENTS_QUERY, json!({ "id": issue_id }))?;
        Ok(ClaimAttachmentRead::Supported(data.issue.and_then(|issue| {
            issue.attachments.nodes.into_iter().find(|att| att.url == CLAIM_ATTACHMENT_URL)
        })))
    }

    /// Move an issue to the named workflow state on its team.
    pub fn update_issue_state_by_name(
        &self,
        issue_id_or_identifier: &str,
        target_state_name: &str,
    ) -> Result<StateTransition> {
        let client = self.on_connected_server()?;
        let Some(found) = client.issue_with_team_states(issue_id_or_identifier)? else {
            return Err(client.no_such_issue(issue_id_or_identifier));
        };
        let target = client.resolve_team_state(&found.team, target_state_name)?;
        if (!found.issue.summary.state.id.is_empty() && found.issue.summary.state.id == target.id)
            || eq_ignore_case_trimmed(&found.issue.summary.state.name, &target.name)
        {
            return Ok(StateTransition::Unchanged { issue: found.issue });
        }
        let previous_state = found.issue.summary.state.name.clone();
        let updated = client.update_issue_state_expecting(
            &found.issue.summary.id,
            &target.id,
            Some(&target.name),
        )?;
        Ok(StateTransition::Moved { issue: updated, previous_state })
    }

    /// Move an issue to the configured Done status when archiving a worktree,
    /// verifying that the issue belongs to `expected_workspace` when known,
    /// leaving issues that are already in a terminal workflow state
    /// (`completed` or `canceled`, such as Canceled or Duplicate) untouched,
    /// and cleaning up any Tempest claim attachment on the issue.
    pub fn update_issue_state_to_done(
        &self,
        issue_id_or_identifier: &str,
        expected_workspace: Option<&str>,
        target_state_name: &str,
    ) -> Result<DoneTransition> {
        let client = self.on_connected_server()?;
        // It may come from a link saved before answers were cleaned.
        let shown = client.without_secret(issue_id_or_identifier);
        let Some(found) = client.issue_with_team_states(issue_id_or_identifier)? else {
            return Err(client.no_such_issue(&shown));
        };
        if let Some(expected) = expected_workspace.map(str::trim).filter(|s| !s.is_empty()) {
            let actual =
                tempest_core::issue::url_workspace(client.tracker(), &found.issue.summary.url);
            if actual.as_deref() != Some(expected) {
                let place = match client.tracker() {
                    IssueTracker::Linear => "Linear workspace",
                    IssueTracker::Ptrack => "ptrack server",
                };
                // From the address in the same link, and from the tracker's
                // answer, which was cleaned of the key as it is written alone.
                let expected = client.without_secret(expected);
                let actual = client.without_secret(&actual.unwrap_or_default());
                return Err(client.api_error(format!(
                    "This worktree belongs to {place} \"{expected}\", but Tempest is connected to \"{actual}\", where {shown} is a different issue."
                )));
            }
        }
        let claim_att_id = found
            .attachments
            .iter()
            .find(|att| att.url == CLAIM_ATTACHMENT_URL)
            .map(|att| att.id.clone());
        let kind = found.issue.summary.state.kind.as_str();
        let transition = if matches!(kind, "completed" | "canceled") {
            StateTransition::SkippedTerminal { issue: found.issue }
        } else {
            let target = client.resolve_team_state(&found.team, target_state_name)?;
            if (!found.issue.summary.state.id.is_empty()
                && found.issue.summary.state.id == target.id)
                || eq_ignore_case_trimmed(&found.issue.summary.state.name, &target.name)
            {
                StateTransition::Unchanged { issue: found.issue }
            } else {
                let previous_state = found.issue.summary.state.name.clone();
                let updated = client.update_issue_state_expecting(
                    &found.issue.summary.id,
                    &target.id,
                    Some(&target.name),
                )?;
                StateTransition::Moved { issue: updated, previous_state }
            }
        };
        let cleanup_warning = claim_att_id.and_then(|att_id| {
            client
                .delete_attachment(&att_id)
                .err()
                .map(|err| format!("Could not remove Tempest claim attachment on {shown}: {err}"))
        });
        Ok(DoneTransition { transition, cleanup_warning })
    }

    /// Verify that an issue is still in `expected_available_status` and, when
    /// `target_in_progress_status` is `Some`, write a unique per-instance claim
    /// attachment (`CLAIM_ATTACHMENT_URL`) when supported by the connection,
    /// transition the issue, and (when a claim attachment was written) wait
    /// `verify_delay` and re-read it to ensure no competing Tempest instance
    /// overwrote it.
    pub fn claim_issue_for_worktree(
        &self,
        issue_id_or_identifier: &str,
        expected_available_status: &str,
        target_in_progress_status: Option<&str>,
        instance_id: &str,
        claim_id: &str,
        verify_delay: Duration,
    ) -> Result<ClaimOutcome> {
        self.claim_issue_for_worktree_unless(
            issue_id_or_identifier,
            expected_available_status,
            target_in_progress_status,
            instance_id,
            claim_id,
            verify_delay,
            || false,
        )
    }

    /// [`claim_issue_for_worktree`](Self::claim_issue_for_worktree), given up
    /// with [`ClaimOutcome::Stopped`] if `stopped` says so once the issue has
    /// been looked up. As long as nothing has been changed, it is asked right
    /// before each request that would change the issue is sent, or, when
    /// claiming changes nothing, right before the issue is returned.
    #[allow(clippy::too_many_arguments)]
    pub fn claim_issue_for_worktree_unless(
        &self,
        issue_id_or_identifier: &str,
        expected_available_status: &str,
        target_in_progress_status: Option<&str>,
        instance_id: &str,
        claim_id: &str,
        verify_delay: Duration,
        stopped: impl Fn() -> bool,
    ) -> Result<ClaimOutcome> {
        let client = self.on_connected_server()?;
        let Some(mut found) = client.issue_with_team_states(issue_id_or_identifier)? else {
            return Ok(ClaimOutcome::NotFound);
        };
        if !eq_ignore_case_trimmed(&found.issue.summary.state.name, expected_available_status) {
            return Ok(ClaimOutcome::NoLongerAvailable {
                current_state: found.issue.summary.state.name,
            });
        }
        client.read_all_labels(&mut found.issue.summary)?;
        let Some(target_name) = target_in_progress_status else {
            let (comments, comments_truncated, comments_warning) = client
                .load_comments_best_effort(
                    &found.issue.summary.id,
                    &found.issue.summary.identifier,
                );
            if stopped() {
                return Ok(ClaimOutcome::Stopped);
            }
            let mut issue = found.issue;
            issue.comments = comments;
            issue.comments_truncated = comments_truncated;
            return Ok(ClaimOutcome::Claimed {
                issue: Box::new(issue),
                moved: false,
                previous_state_id: None,
                claim_attachment_id: None,
                comments_warning,
            });
        };
        let target = client.resolve_team_state(&found.team, target_name)?;
        let attachment_id = match client.upsert_claim_attachment(
            &found.issue.summary.id,
            instance_id,
            claim_id,
            &stopped,
        )? {
            ClaimAttachmentWrite::Written(id) => Some(id),
            ClaimAttachmentWrite::Unsupported => None,
            ClaimAttachmentWrite::Stopped => return Ok(ClaimOutcome::Stopped),
        };
        // With its attachment the issue is claimed, and that is carried through.
        let stopped = || attachment_id.is_none() && stopped();

        let in_place =
            !found.issue.summary.state.id.is_empty() && found.issue.summary.state.id == target.id;
        let (updated, previous_state_id) = if in_place {
            (found.issue, None)
        } else {
            let prev = (!found.issue.summary.state.id.is_empty())
                .then(|| found.issue.summary.state.id.clone());
            // The labels are read again with the new status: whoever claims
            // looks at them once more, and they can have changed by now.
            let moved = client
                .update_issue_state_unless(
                    &found.issue.summary.id,
                    &target.id,
                    Some(&target.name),
                    &stopped,
                )
                .and_then(|mut updated| {
                    if let Some(updated) = &mut updated {
                        client.read_all_labels(&mut updated.summary)?;
                    }
                    Ok(updated)
                });
            match moved {
                Ok(Some(updated)) => (updated, prev),
                Ok(None) => return Ok(ClaimOutcome::Stopped),
                Err(error) => {
                    let mut rollback_notes = Vec::new();
                    if let Some(prev_id) = &prev
                        && let Err(rb_err) =
                            client.update_issue_state(&found.issue.summary.id, prev_id)
                    {
                        rollback_notes.push(format!("could not restore previous status: {rb_err}"));
                    }
                    if let Some(att_id) = &attachment_id
                        && let Err(del_err) = client.delete_attachment(att_id)
                    {
                        rollback_notes
                            .push(format!("could not remove claim attachment: {del_err}"));
                    }
                    if rollback_notes.is_empty() {
                        return Err(error);
                    }
                    return Err(Error::Api(
                        client.tracker(),
                        format!("{error}; rollback incomplete ({})", rollback_notes.join("; ")),
                    ));
                }
            }
        };

        if let Some(att_id) = &attachment_id {
            if !verify_delay.is_zero() {
                std::thread::sleep(verify_delay);
            }

            let current_claim = match client.read_claim_attachment(&updated.summary.id) {
                Ok(ClaimAttachmentRead::Supported(claim)) => Some(claim),
                Ok(ClaimAttachmentRead::Unsupported) => None,
                Err(verify_err) => {
                    // Verification failed after we moved the ticket: roll back our
                    // state change and claim attachment so the ticket is not left
                    // stranded in In Progress without a worktree.
                    let mut rollback_notes = Vec::new();
                    if let Some(prev_id) = &previous_state_id
                        && let Err(rb_err) = client.update_issue_state(&updated.summary.id, prev_id)
                    {
                        rollback_notes.push(format!("could not restore previous status: {rb_err}"));
                    }
                    if let Err(del_err) = client.delete_attachment(att_id) {
                        rollback_notes
                            .push(format!("could not remove claim attachment: {del_err}"));
                    }
                    if rollback_notes.is_empty() {
                        return Err(verify_err);
                    }
                    return Err(Error::Api(
                        client.tracker(),
                        format!(
                            "{verify_err}; rollback incomplete ({})",
                            rollback_notes.join("; ")
                        ),
                    ));
                }
            };
            if let Some(current_claim) = current_claim {
                let surviving_claim_id = current_claim
                    .as_ref()
                    .and_then(|att| att.metadata.get("claimId"))
                    .and_then(Value::as_str);
                if surviving_claim_id != Some(claim_id) {
                    let winner_instance = current_claim
                        .as_ref()
                        .and_then(|att| att.metadata.get("instanceId"))
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    return Ok(ClaimOutcome::ClaimedByAnother { winner_instance });
                }
            }
        }

        let (comments, comments_truncated, comments_warning) =
            client.load_comments_best_effort(&updated.summary.id, &updated.summary.identifier);
        if in_place && stopped() {
            return Ok(ClaimOutcome::Stopped);
        }
        let mut updated = updated;
        updated.comments = comments;
        updated.comments_truncated = comments_truncated;

        Ok(ClaimOutcome::Claimed {
            issue: Box::new(updated),
            moved: !in_place,
            previous_state_id,
            claim_attachment_id: attachment_id,
            comments_warning,
        })
    }

    /// Release a ticket claim that was interrupted before a worktree launch was
    /// recorded, only if the issue is still held by this claim. Never reverts a
    /// status the user changed since, nor a claim overwritten by another
    /// Tempest instance.
    #[allow(clippy::too_many_arguments)]
    pub fn release_interrupted_claim(
        &self,
        issue_id_or_identifier: &str,
        issue_url: &str,
        claim_id: &str,
        confirmed_claimed: bool,
        moved: bool,
        expected_in_progress_status: &str,
        fallback_available_status: &str,
        previous_state_id: Option<&str>,
        claim_attachment_id: Option<&str>,
    ) -> Result<ReleaseClaimOutcome> {
        let client = self.on_server_of(issue_url).on_connected_server()?;
        let shown = client.without_secret(issue_id_or_identifier);
        let Some(found) = client.issue_with_team_states(issue_id_or_identifier)? else {
            return Ok(ReleaseClaimOutcome::AlreadySettled);
        };
        let expected_workspace = tempest_core::issue::url_workspace(client.tracker(), issue_url);
        if let Some(expected) =
            expected_workspace.as_deref().map(str::trim).filter(|s| !s.is_empty())
        {
            let actual =
                tempest_core::issue::url_workspace(client.tracker(), &found.issue.summary.url);
            if actual.as_deref() != Some(expected) {
                let place = match client.tracker() {
                    IssueTracker::Linear => "Linear workspace",
                    IssueTracker::Ptrack => "ptrack server",
                };
                let expected = client.without_secret(expected);
                let actual = client.without_secret(&actual.unwrap_or_default());
                return Err(client.api_error(format!(
                    "This ticket belongs to {place} \"{expected}\", but Tempest is connected to \"{actual}\", where {shown} is a different issue."
                )));
            }
        }

        let claim_att = found.attachments.iter().find(|att| att.url == CLAIM_ATTACHMENT_URL);
        let (our_attachment_id, proved_ours) = match claim_att {
            Some(att) => {
                let att_claim_id = att.metadata.get("claimId").and_then(Value::as_str);
                let matches = match att_claim_id {
                    Some(id) => id == claim_id,
                    None => claim_attachment_id == Some(att.id.as_str()),
                };
                if !matches {
                    return Ok(ReleaseClaimOutcome::AlreadySettled);
                }
                (Some(att.id.as_str()), true)
            }
            None => {
                // Without an attachment, only roll back when the claim finished
                // without attachment support (for example Claude's connector).
                if confirmed_claimed && claim_attachment_id.is_none() {
                    (None, true)
                } else {
                    return Ok(ReleaseClaimOutcome::AlreadySettled);
                }
            }
        };

        let mut warnings = Vec::new();
        let mut restored = false;
        let mut restored_to = None;
        let still_in_progress =
            eq_ignore_case_trimmed(&found.issue.summary.state.name, expected_in_progress_status);

        if proved_ours && still_in_progress && (!confirmed_claimed || moved) {
            let target_state = if let Some(prev_id) = previous_state_id {
                let name = found
                    .team
                    .states
                    .nodes
                    .iter()
                    .find(|s| s.id == prev_id)
                    .map(|s| s.name.clone());
                Some((prev_id.to_owned(), name))
            } else if !confirmed_claimed {
                client
                    .resolve_team_state(&found.team, fallback_available_status)
                    .ok()
                    .map(|s| (s.id.clone(), Some(s.name.clone())))
            } else {
                None
            };
            match target_state {
                Some((target_id, target_name)) => {
                    if found.issue.summary.state.id != target_id {
                        let updated = client.update_issue_state_expecting(
                            &found.issue.summary.id,
                            &target_id,
                            target_name.as_deref(),
                        )?;
                        restored = true;
                        restored_to = Some(updated.summary.state.name)
                            .filter(|s| !s.is_empty())
                            .or(target_name);
                    }
                }
                None => {
                    warnings.push(format!(
                        "could not restore previous {} status because its previous state was not known",
                        client.tracker()
                    ));
                }
            }
        }

        if let Some(att_id) = our_attachment_id
            && let Err(err) = client.delete_attachment(att_id)
        {
            warnings.push(format!(
                "could not remove {} claim marker: {}",
                client.tracker(),
                one_line_error(&err)
            ));
        }

        if !restored && our_attachment_id.is_none() && warnings.is_empty() {
            return Ok(ReleaseClaimOutcome::AlreadySettled);
        }

        Ok(ReleaseClaimOutcome::Released { restored, restored_to, warnings })
    }

    /// Find "Available" issues matching a repository's configuration,
    /// ordered by priority (Urgent → High → Medium → Low → None) and then
    /// lowest issue number first. Pages through all matching issues so older
    /// high-priority tickets beyond the first few pages are not starved.
    pub fn find_available_issues(&self, config: &LinearRepoConfig) -> Result<Vec<IssueSummary>> {
        const MAX_AVAILABLE_ISSUES: usize = 10_000;
        const MAX_PAGES: usize = 200;
        let query = available_issues_query(config);
        let mut issues = Vec::new();
        let mut after: Option<String> = None;
        let mut seen_cursors: HashSet<String> = HashSet::new();
        let mut pages = 0usize;
        loop {
            pages += 1;
            let page = self.search_issues(&query, 100, after.as_deref())?;
            issues.extend(page.nodes);
            match page.next {
                Some(next)
                    if pages < MAX_PAGES
                        && issues.len() < MAX_AVAILABLE_ISSUES
                        && seen_cursors.insert(next.clone()) =>
                {
                    after = Some(next);
                }
                _ => break,
            }
        }
        // Defense in depth: verify state name matches (Unicode case-insensitive)
        // even if a proxy or test stub ignores filters.
        let wanted_state = config.effective_available_status();
        issues.retain(|issue| eq_ignore_case_trimmed(&issue.state.name, wanted_state));
        sort_available_issues(&mut issues);
        Ok(issues)
    }

    /// Find a workflow state in `team` by name (exact trimmed match first, then
    /// case-insensitive trimmed match).
    fn resolve_team_state<'a>(
        &self,
        team: &'a TeamWithStates,
        target_name: &str,
    ) -> Result<&'a WorkflowState> {
        let wanted = target_name.trim();
        if wanted.is_empty() {
            return Err(
                self.api_error(format!("No target {} status is configured.", self.tracker()))
            );
        }
        if let Some(exact) = team.states.nodes.iter().find(|s| s.name.trim() == wanted) {
            return Ok(exact);
        }
        if let Some(ci) = team.states.nodes.iter().find(|s| eq_ignore_case_trimmed(&s.name, wanted))
        {
            return Ok(ci);
        }
        let available: Vec<String> =
            team.sorted_states().into_iter().map(|s| s.name.clone()).collect();
        Err(Error::MissingWorkflowState {
            tracker: self.tracker(),
            team_key: team.key.clone(),
            state_name: wanted.to_owned(),
            available,
        })
    }
}

/// Unicode case-insensitive comparison after trimming surrounding whitespace.
fn eq_ignore_case_trimmed(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

/// Build the [`IssueQuery`] for a repository's automatic Linear ticket pickup.
pub fn available_issues_query(config: &LinearRepoConfig) -> IssueQuery {
    let mine = match config.effective_scope() {
        LinearTicketScope::Any => Mine::Any,
        LinearTicketScope::UnassignedOrMine => Mine::UnassignedOrAssigned,
        LinearTicketScope::AssignedToMe => Mine::Assigned,
    };
    IssueQuery {
        mine,
        open_only: false,
        state_name_ignore_case: Some(config.effective_available_status().to_owned()),
        team_keys: config.effective_team_key().map(|k| vec![k.to_owned()]).unwrap_or_default(),
        label_names: config.effective_label().map(|l| vec![l.to_owned()]).unwrap_or_default(),
        ..IssueQuery::default()
    }
}

/// Sort available tickets by priority (Urgent=1, High=2, Medium=3, Low=4,
/// None=0 last), then lowest issue number first so older tickets do not starve.
pub fn sort_available_issues(issues: &mut [IssueSummary]) {
    let priority_rank = |priority: f64| match priority.round() as i64 {
        1 => 1,
        2 => 2,
        3 => 3,
        4 => 4,
        _ => 5,
    };
    issues.sort_by(|a, b| {
        priority_rank(a.priority)
            .cmp(&priority_rank(b.priority))
            .then_with(|| a.number.total_cmp(&b.number))
            .then_with(|| a.identifier.cmp(&b.identifier))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_become_linear_filters() {
        assert_eq!(IssueQuery::default().filter(), json!({}));
        assert_eq!(
            IssueQuery { mine: Mine::Assigned, ..Default::default() }.filter(),
            json!({ "assignee": { "isMe": { "eq": true } } })
        );
        let query = IssueQuery {
            team_keys: vec!["TEM".into()],
            label_names: vec!["Bug".into()],
            priorities: vec![1, 2],
            ..IssueQuery::open_mine()
        };
        assert_eq!(
            query.filter(),
            json!({ "and": [
                { "or": [
                    { "assignee": { "isMe": { "eq": true } } },
                    { "creator": { "isMe": { "eq": true } } }
                ] },
                { "state": { "type": { "nin": ["completed", "canceled"] } } },
                { "team": { "key": { "in": ["TEM"] } } },
                { "labels": { "some": { "name": { "in": ["Bug"] } } } },
                { "priority": { "in": [1, 2] } }
            ] })
        );
    }
}
