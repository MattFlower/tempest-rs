//! Pull request review-comment monitor, poller and draft reply manager.
//!
//! Ported from tempest2's `src/bun/pr/{pr-models,draft-manager,pr-poller,pr-monitor}.ts`.
//! No UI dependency: polling (`gh` calls) and state updates are separated so
//! callers run blocking `gh` commands on background executors and apply results
//! without holding locks across I/O.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};

use super::Tools;
use super::review;

/// Default poll interval for active PR monitors (60 s, matching tempest2).
pub const DEFAULT_POLL_INTERVAL_SECS: u64 = 60;

/// Safety cap on GraphQL pagination pages for resolved review threads.
const MAX_GRAPHQL_PAGES: usize = 50;

// --- Models (`pr-models.ts`) ---

/// Configuration for monitoring one pull request in a worktree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrMonitorConfig {
    #[serde(alias = "workspacePath")]
    pub worktree_path: String,
    pub pr_number: u64,
    #[serde(rename = "prURL", alias = "prUrl")]
    pub pr_url: String,
    pub owner: String,
    pub repo: String,
}

/// Stored GitHub pull request review comment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrComment {
    pub node_id: String,
    /// REST API numeric comment ID.
    pub comment_id: u64,
    /// Thread root comment ID when this comment is a follow-up reply.
    /// GitHub's `/comments/{id}/replies` endpoint requires the root comment ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_reply_to_id: Option<u64>,
    pub author: String,
    pub body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
    pub created_at: String,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff_hunk: Option<String>,
}

impl PrComment {
    /// REST comment ID to pass to `/pulls/{number}/comments/{id}/replies`.
    pub fn reply_target_comment_id(&self) -> u64 {
        self.in_reply_to_id.unwrap_or(self.comment_id)
    }
}

/// Lifecycle state of a draft reply submitted by an agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DraftStatus {
    Pending,
    Approved,
    Sent,
    Failed,
    Dismissed,
}

/// Draft reply to a pull request review comment, awaiting human approval.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrDraft {
    pub id: String,
    #[serde(alias = "workspacePath")]
    pub worktree_path: String,
    /// GitHub node ID of the PR review comment this replies to.
    pub node_id: String,
    pub reply_text: String,
    pub has_code_change: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit_description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit_ref: Option<String>,
    pub created_at: String,
    pub status: DraftStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_message: Option<String>,
    // Original comment context.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original_author: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original_body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original_line: Option<u64>,
}

/// JSON body POSTed by the `tempest-pr` channel server when submitting a draft.
/// Uses snake_case to match tempest2's `DraftPostBody` external contract.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftPostBody {
    pub node_id: String,
    pub reply_text: String,
    pub has_code_change: bool,
    #[serde(default)]
    pub commit_description: Option<String>,
    #[serde(default)]
    pub commit_ref: Option<String>,
}

/// GitHub REST API user object on a review comment.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubUser {
    #[serde(default)]
    pub login: String,
}

fn deserialize_github_user<'de, D>(deserializer: D) -> Result<GitHubUser, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<GitHubUser>::deserialize(deserializer)?.unwrap_or_default())
}

/// GitHub REST API pull request review comment shape.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubReviewComment {
    pub id: u64,
    pub node_id: String,
    #[serde(default)]
    pub in_reply_to_id: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_github_user")]
    pub user: GitHubUser,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub line: Option<u64>,
    #[serde(default)]
    pub diff_hunk: Option<String>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub html_url: String,
}

// --- DraftManager (`draft-manager.ts`) ---

/// In-memory store for PR draft replies across worktrees.
#[derive(Clone, Debug, Default)]
pub struct DraftManager {
    drafts: Vec<PrDraft>,
}

impl DraftManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a draft reply. If a draft already exists for `(worktree_path, body.node_id)`,
    /// returns the existing draft with `inserted = false` without adding a duplicate.
    pub fn add_draft(
        &mut self,
        body: DraftPostBody,
        worktree_path: &str,
        stored_comments: &HashMap<String, PrComment>,
        now_iso: String,
    ) -> (PrDraft, bool) {
        if let Some(existing) = self
            .drafts
            .iter()
            .find(|d| d.worktree_path == worktree_path && d.node_id == body.node_id)
        {
            return (existing.clone(), false);
        }

        let stored = stored_comments.get(&body.node_id);
        let draft = PrDraft {
            id: uuid::Uuid::new_v4().to_string(),
            worktree_path: worktree_path.to_owned(),
            node_id: body.node_id,
            reply_text: body.reply_text,
            has_code_change: body.has_code_change,
            commit_description: body.commit_description,
            commit_ref: body.commit_ref,
            created_at: now_iso,
            status: DraftStatus::Pending,
            failure_message: None,
            original_author: stored.map(|c| c.author.clone()),
            original_body: stored.map(|c| c.body.clone()),
            original_path: stored.and_then(|c| c.path.clone()),
            original_line: stored.and_then(|c| c.line),
        };
        self.drafts.push(draft.clone());
        (draft, true)
    }

    pub fn get_drafts(&self, worktree_path: &str) -> Vec<PrDraft> {
        self.drafts.iter().filter(|d| d.worktree_path == worktree_path).cloned().collect()
    }

    pub fn get_pending_drafts(&self, worktree_path: &str) -> Vec<PrDraft> {
        self.drafts
            .iter()
            .filter(|d| d.worktree_path == worktree_path && d.status == DraftStatus::Pending)
            .cloned()
            .collect()
    }

    pub fn get_draft_by_id(&self, id: &str) -> Option<&PrDraft> {
        self.drafts.iter().find(|d| d.id == id)
    }

    pub fn approve_draft(&mut self, id: &str) -> Option<PrDraft> {
        let draft = self.drafts.iter_mut().find(|d| d.id == id)?;
        draft.status = DraftStatus::Approved;
        draft.failure_message = None;
        Some(draft.clone())
    }

    pub fn mark_sent(&mut self, id: &str) -> Option<PrDraft> {
        let draft = self.drafts.iter_mut().find(|d| d.id == id)?;
        draft.status = DraftStatus::Sent;
        draft.failure_message = None;
        Some(draft.clone())
    }

    pub fn mark_failed(&mut self, id: &str, message: impl Into<String>) -> Option<PrDraft> {
        let draft = self.drafts.iter_mut().find(|d| d.id == id)?;
        draft.status = DraftStatus::Failed;
        draft.failure_message = Some(message.into());
        Some(draft.clone())
    }

    pub fn update_draft_text(&mut self, id: &str, text: impl Into<String>) -> Option<PrDraft> {
        let draft = self.drafts.iter_mut().find(|d| d.id == id)?;
        draft.reply_text = text.into();
        Some(draft.clone())
    }

    pub fn dismiss_draft(&mut self, id: &str) -> bool {
        if let Some(idx) = self.drafts.iter().position(|d| d.id == id) {
            self.drafts.remove(idx);
            true
        } else {
            false
        }
    }

    /// Have `drafts` be the drafts of `worktree_path`.
    fn restore(&mut self, worktree_path: &str, drafts: Vec<PrDraft>) {
        self.clear(worktree_path);
        self.drafts.extend(drafts);
    }

    pub fn clear(&mut self, worktree_path: &str) -> bool {
        let before = self.drafts.len();
        self.drafts.retain(|d| d.worktree_path != worktree_path);
        self.drafts.len() != before
    }
}

// --- PRPoller pure functions (`pr-poller.ts`) ---

/// Parse review comments from `gh api repos/.../pulls/.../comments --paginate`.
///
/// Accepts a single JSON array or concatenated JSON arrays (what `gh api --paginate`
/// emits across pages). Returns an empty vector on invalid or non-array JSON.
pub fn parse_comments(json_str: &str) -> Vec<GitHubReviewComment> {
    let trimmed = json_str.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for item in serde_json::Deserializer::from_str(trimmed).into_iter::<Value>() {
        let Ok(Value::Array(array)) = item else {
            return Vec::new();
        };
        for value in array {
            if let Ok(comment) = serde_json::from_value::<GitHubReviewComment>(value) {
                out.push(comment);
            }
        }
    }
    out
}

/// Filter fetched comments to those that are unseen, not authored by
/// `current_user`, and not in a resolved review thread.
pub fn filter_new(
    comments: &[GitHubReviewComment],
    seen: &HashSet<String>,
    current_user: &str,
    resolved_node_ids: &HashSet<String>,
) -> Vec<GitHubReviewComment> {
    comments
        .iter()
        .filter(|c| {
            !seen.contains(&c.node_id)
                && c.user.login != current_user
                && !resolved_node_ids.contains(&c.node_id)
        })
        .cloned()
        .collect()
}

/// Convert a GitHub REST review comment into a stored [`PrComment`].
pub fn to_stored_comment(comment: &GitHubReviewComment) -> PrComment {
    PrComment {
        node_id: comment.node_id.clone(),
        comment_id: comment.id,
        in_reply_to_id: comment.in_reply_to_id,
        author: comment.user.login.clone(),
        body: comment.body.clone(),
        path: comment.path.clone(),
        line: comment.line,
        diff_hunk: comment.diff_hunk.clone(),
        created_at: comment.created_at.clone(),
        url: comment.html_url.clone(),
    }
}

/// Extract comment node IDs belonging to resolved review threads from a GraphQL response.
/// Returns an empty set on malformed JSON so comments are never dropped on parse failure.
pub fn parse_resolved_node_ids(json_str: &str) -> HashSet<String> {
    let mut ids = HashSet::new();
    let Ok(value) = serde_json::from_str::<Value>(json_str) else {
        return ids;
    };
    collect_resolved_node_ids(&value, &mut ids);
    ids
}

fn collect_resolved_node_ids(value: &Value, ids: &mut HashSet<String>) {
    let Some(threads) =
        value["data"]["repository"]["pullRequest"]["reviewThreads"]["nodes"].as_array()
    else {
        return;
    };
    for thread in threads {
        if thread["isResolved"].as_bool() == Some(true)
            && let Some(comments) = thread["comments"]["nodes"].as_array()
        {
            for comment in comments {
                if let Some(id) = comment["id"].as_str() {
                    ids.insert(id.to_owned());
                }
            }
        }
    }
}

/// Build the SSE `data` JSON payload for a `new_comment` event, matching
/// tempest2's `PRMonitor` wire format.
pub fn new_comment_event_json(comment: &PrComment) -> String {
    json!({
        "node_id": comment.node_id,
        "author": comment.author,
        "body": comment.body,
        "path": comment.path.as_deref().unwrap_or(""),
        "line": comment.line,
        "diff_hunk": comment.diff_hunk.as_deref().unwrap_or(""),
        "url": comment.url,
    })
    .to_string()
}

// --- PRPoller `gh` I/O (blocking; call off the main thread) ---

/// Result of one blocking `gh` poll for a monitored pull request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PollSnapshot {
    pub current_user: Option<String>,
    pub comments: Vec<GitHubReviewComment>,
    pub resolved_node_ids: HashSet<String>,
}

/// Fetch the authenticated GitHub login via `gh api user --jq .login`.
/// Returns an empty string on error (matching tempest2).
pub fn fetch_current_user(tools: &Tools) -> String {
    let Ok(output) = review::gh(tools, &["api", "user", "--jq", ".login"]) else {
        return String::new();
    };
    if output.code != 0 {
        return String::new();
    }
    output.stdout.trim().to_owned()
}

/// Fetch all review comments on a pull request via `gh api ... --paginate`.
pub fn fetch_review_comments(
    tools: &Tools,
    owner: &str,
    repo: &str,
    pr_number: u64,
) -> Result<Vec<GitHubReviewComment>, String> {
    if let Some(invalid) = review::invalid_ref(owner, repo, pr_number) {
        return Err(invalid.to_owned());
    }
    let endpoint = format!("repos/{owner}/{repo}/pulls/{pr_number}/comments");
    let output = review::gh(tools, &["api", &endpoint, "--paginate"])?;
    if output.code != 0 {
        return Err(review::gh_error(
            &output,
            &format!("gh api {endpoint} --paginate failed (exit {})", output.code),
        ));
    }
    Ok(parse_comments(&output.stdout))
}

fn resolved_threads_query(owner: &str, repo: &str, pr_number: u64, after: Option<&str>) -> String {
    let after = match after {
        Some(cursor) => format!(", after: {}", Value::String(cursor.to_owned())),
        None => String::new(),
    };
    format!(
        "query {{ repository(owner: {}, name: {}) {{ pullRequest(number: {pr_number}) {{ \
         reviewThreads(first: 100{after}) {{ pageInfo {{ hasNextPage endCursor }} \
         nodes {{ isResolved comments(first: 100) {{ nodes {{ id }} }} }} \
         }} }} }} }}",
        Value::String(owner.to_owned()),
        Value::String(repo.to_owned()),
    )
}

/// Fetch resolved thread comment node IDs via GraphQL.
/// Returns an empty set on failure so comments are never missed.
pub fn fetch_resolved_node_ids(
    tools: &Tools,
    owner: &str,
    repo: &str,
    pr_number: u64,
) -> HashSet<String> {
    if review::invalid_ref(owner, repo, pr_number).is_some() {
        return HashSet::new();
    }
    let mut ids = HashSet::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_GRAPHQL_PAGES {
        let query =
            format!("query={}", resolved_threads_query(owner, repo, pr_number, cursor.as_deref()));
        let Ok(output) = review::gh(tools, &["api", "graphql", "-f", &query]) else {
            return ids;
        };
        if output.code != 0 {
            return ids;
        }
        let Ok(value) = serde_json::from_str::<Value>(&output.stdout) else {
            return ids;
        };
        collect_resolved_node_ids(&value, &mut ids);
        let conn = &value["data"]["repository"]["pullRequest"]["reviewThreads"];
        let has_next = conn["pageInfo"]["hasNextPage"].as_bool() == Some(true);
        let next =
            conn["pageInfo"]["endCursor"].as_str().filter(|s| !s.is_empty()).map(str::to_owned);
        if has_next && next.is_some() {
            cursor = next;
        } else {
            break;
        }
    }
    ids
}

/// Run one blocking poll cycle against GitHub for `config`.
/// When `known_user` is `None`, fetches the authenticated GitHub user first.
pub fn fetch_poll_snapshot(
    tools: &Tools,
    config: &PrMonitorConfig,
    known_user: Option<&str>,
) -> Result<PollSnapshot, String> {
    let current_user = match known_user {
        Some(_) => None,
        None => Some(fetch_current_user(tools)),
    };
    let comments = fetch_review_comments(tools, &config.owner, &config.repo, config.pr_number)?;
    let resolved_node_ids =
        fetch_resolved_node_ids(tools, &config.owner, &config.repo, config.pr_number);
    Ok(PollSnapshot { current_user, comments, resolved_node_ids })
}

/// Post an approved draft reply back to GitHub.
pub fn post_reply_to_github(
    tools: &Tools,
    owner: &str,
    repo: &str,
    pr_number: u64,
    comment_id: u64,
    reply_text: &str,
) -> Result<(), String> {
    review::reply_to_comment(tools, owner, repo, pr_number, comment_id, reply_text)
}

// --- PrMonitorStore (`pr-monitor.ts` state machine) ---

/// Details required to POST an approved draft reply to GitHub off the main thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApproveTarget {
    pub draft_id: String,
    pub worktree_path: String,
    pub owner: String,
    pub repo: String,
    pub pr_number: u64,
    pub comment_id: u64,
    pub reply_text: String,
}

#[derive(Clone, Debug)]
struct MonitorState {
    config: PrMonitorConfig,
    seen_node_ids: HashSet<String>,
    current_user: Option<String>,
    stored_comments: HashMap<String, PrComment>,
    last_poll: Option<String>,
}

/// A monitor of a worktree that was stopped and may be wanted again.
#[derive(Clone, Debug)]
pub struct PausedMonitor {
    state: MonitorState,
    drafts: Vec<PrDraft>,
}

impl PausedMonitor {
    pub fn config(&self) -> &PrMonitorConfig {
        &self.state.config
    }

    /// As [`PrMonitorStore::finish_approve_draft`], for a reply that was being
    /// posted when the monitor was stopped. Returns whether it is one of its.
    pub fn finish_approve_draft(&mut self, draft_id: &str, result: &Result<(), String>) -> bool {
        let Some(draft) = self.drafts.iter_mut().find(|draft| draft.id == draft_id) else {
            return false;
        };
        draft.failure_message = result.as_ref().err().cloned();
        draft.status = match result {
            Ok(()) => DraftStatus::Sent,
            Err(_) => DraftStatus::Failed,
        };
        true
    }
}

/// Pure in-memory orchestrator for all active PR monitors and their drafts.
#[derive(Clone, Debug, Default)]
pub struct PrMonitorStore {
    monitors: HashMap<String, MonitorState>,
    drafts: DraftManager,
}

impl PrMonitorStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Start monitoring a pull request for `config.worktree_path`.
    /// Replaces any existing monitor and clears existing drafts for that worktree.
    pub fn start_monitor(&mut self, config: PrMonitorConfig) {
        self.stop_monitor(&config.worktree_path);
        let key = config.worktree_path.clone();
        self.monitors.insert(
            key,
            MonitorState {
                config,
                seen_node_ids: HashSet::new(),
                current_user: None,
                stored_comments: HashMap::new(),
                last_poll: None,
            },
        );
    }

    /// Stop monitoring `worktree_path` and clear its drafts. Returns `true` if a
    /// monitor was active.
    pub fn stop_monitor(&mut self, worktree_path: &str) -> bool {
        let removed = self.monitors.remove(worktree_path).is_some();
        self.drafts.clear(worktree_path);
        removed
    }

    /// What [`Self::resume_monitor`] needs to go on with the monitor of
    /// `worktree_path` after it was stopped: what it has seen, and its drafts.
    pub fn paused_monitor(&self, worktree_path: &str) -> Option<PausedMonitor> {
        let state = self.monitors.get(worktree_path)?.clone();
        Some(PausedMonitor { state, drafts: self.drafts.get_drafts(worktree_path) })
    }

    /// Go on with a monitor where it was, in place of the one that
    /// [`Self::start_monitor`] has just started.
    pub fn resume_monitor(&mut self, paused: PausedMonitor) {
        let path = paused.state.config.worktree_path.clone();
        self.drafts.restore(&path, paused.drafts);
        self.monitors.insert(path, paused.state);
    }

    pub fn is_empty(&self) -> bool {
        self.monitors.is_empty()
    }

    pub fn is_monitoring(&self, worktree_path: &str) -> bool {
        self.monitors.contains_key(worktree_path)
    }

    pub fn get_monitor_config(&self, worktree_path: &str) -> Option<&PrMonitorConfig> {
        self.monitors.get(worktree_path).map(|m| &m.config)
    }

    pub fn monitored_configs(&self) -> Vec<PrMonitorConfig> {
        self.monitors.values().map(|m| m.config.clone()).collect()
    }

    pub fn current_user(&self, worktree_path: &str) -> Option<&str> {
        self.monitors.get(worktree_path).and_then(|m| m.current_user.as_deref())
    }

    pub fn get_last_poll(&self, worktree_path: &str) -> Option<&str> {
        self.monitors.get(worktree_path).and_then(|m| m.last_poll.as_deref())
    }

    /// Resolve a workspace identifier sent by `tempest-pr` to an active monitored
    /// worktree path: prefers an exact full-path match, with a basename fallback
    /// matching tempest2's `findMonitorByWorkspace`.
    pub fn find_worktree_for_channel_key(&self, workspace_key: &str) -> Option<String> {
        if self.monitors.contains_key(workspace_key) {
            return Some(workspace_key.to_owned());
        }
        for path in self.monitors.keys() {
            let name = path.rsplit('/').next().unwrap_or("");
            if !name.is_empty() && name == workspace_key {
                return Some(path.clone());
            }
        }
        None
    }

    /// Apply a completed poll snapshot to the monitor for `worktree_path`.
    /// Returns the newly discovered comments to push to SSE clients.
    /// Drops stale snapshots if monitoring stopped or switched to another PR.
    pub fn apply_poll_snapshot(
        &mut self,
        worktree_path: &str,
        expected_pr_number: u64,
        snapshot: PollSnapshot,
        now_iso: String,
    ) -> Vec<PrComment> {
        let Some(monitor) = self.monitors.get_mut(worktree_path) else {
            return Vec::new();
        };
        if monitor.config.pr_number != expected_pr_number {
            return Vec::new();
        }
        if let Some(user) = snapshot.current_user {
            monitor.current_user = Some(user);
        }
        let user = monitor.current_user.as_deref().unwrap_or("");
        let new_raw = filter_new(
            &snapshot.comments,
            &monitor.seen_node_ids,
            user,
            &snapshot.resolved_node_ids,
        );
        for comment in &snapshot.comments {
            monitor.seen_node_ids.insert(comment.node_id.clone());
        }
        let mut stored_new = Vec::with_capacity(new_raw.len());
        for comment in &new_raw {
            let stored = to_stored_comment(comment);
            monitor.stored_comments.insert(stored.node_id.clone(), stored.clone());
            stored_new.push(stored);
        }
        monitor.last_poll = Some(now_iso);
        stored_new
    }

    /// Record a completed poll attempt even when fetching failed.
    pub fn mark_poll_complete(
        &mut self,
        worktree_path: &str,
        expected_pr_number: u64,
        now_iso: String,
    ) {
        if let Some(monitor) = self.monitors.get_mut(worktree_path)
            && monitor.config.pr_number == expected_pr_number
        {
            monitor.last_poll = Some(now_iso);
        }
    }

    /// Record a draft submitted via `pr-channel.sock`.
    /// Returns `Some((worktree_path, draft, inserted))` if a matching monitor exists.
    pub fn receive_draft(
        &mut self,
        workspace_key: &str,
        body: DraftPostBody,
        now_iso: String,
    ) -> Option<(String, PrDraft, bool)> {
        let worktree_path = self.find_worktree_for_channel_key(workspace_key)?;
        let stored_comments = &self.monitors.get(&worktree_path)?.stored_comments;
        let (draft, inserted) =
            self.drafts.add_draft(body, &worktree_path, stored_comments, now_iso);
        Some((worktree_path, draft, inserted))
    }

    pub fn get_drafts(&self, worktree_path: &str) -> Vec<PrDraft> {
        self.drafts.get_drafts(worktree_path)
    }

    pub fn get_pending_drafts(&self, worktree_path: &str) -> Vec<PrDraft> {
        self.drafts.get_pending_drafts(worktree_path)
    }

    pub fn get_draft_by_id(&self, id: &str) -> Option<&PrDraft> {
        self.drafts.get_draft_by_id(id)
    }

    /// Mark a draft as `Approved` and return the GitHub target needed to post it.
    /// If the monitor or original comment is missing, marks the draft `Failed` and
    /// returns an error (matching tempest2's `PRMonitor.approveDraft`).
    pub fn begin_approve_draft(&mut self, draft_id: &str) -> Result<ApproveTarget, String> {
        let Some(draft) = self.drafts.approve_draft(draft_id) else {
            return Err("Draft not found".to_owned());
        };
        let Some(monitor) = self.monitors.get(&draft.worktree_path) else {
            let msg = "No active monitor for this workspace".to_owned();
            self.drafts.mark_failed(draft_id, &msg);
            return Err(msg);
        };
        let Some(stored) = monitor.stored_comments.get(&draft.node_id) else {
            let msg = "Original comment not found in stored comments".to_owned();
            self.drafts.mark_failed(draft_id, &msg);
            return Err(msg);
        };
        Ok(ApproveTarget {
            draft_id: draft.id,
            worktree_path: draft.worktree_path,
            owner: monitor.config.owner.clone(),
            repo: monitor.config.repo.clone(),
            pr_number: monitor.config.pr_number,
            comment_id: stored.reply_target_comment_id(),
            reply_text: draft.reply_text,
        })
    }

    /// Finalize an approve attempt with the result from `post_reply_to_github`.
    pub fn finish_approve_draft(
        &mut self,
        draft_id: &str,
        result: Result<(), String>,
    ) -> Option<PrDraft> {
        match result {
            Ok(()) => self.drafts.mark_sent(draft_id),
            Err(err) => self.drafts.mark_failed(draft_id, err),
        }
    }

    pub fn update_draft_text(
        &mut self,
        draft_id: &str,
        text: impl Into<String>,
    ) -> Option<PrDraft> {
        self.drafts.update_draft_text(draft_id, text)
    }

    pub fn dismiss_draft(&mut self, draft_id: &str) -> Option<String> {
        let worktree = self.drafts.get_draft_by_id(draft_id)?.worktree_path.clone();
        self.drafts.dismiss_draft(draft_id).then_some(worktree)
    }

    pub fn shutdown(&mut self) {
        let paths: Vec<String> = self.monitors.keys().cloned().collect();
        for path in paths {
            self.stop_monitor(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use crate::config::{AppConfig, PathResolver};

    use super::*;

    // --- Helpers ---

    fn make_post_body(node_id: &str) -> DraftPostBody {
        DraftPostBody {
            node_id: node_id.to_owned(),
            reply_text: "Thanks for the feedback!".to_owned(),
            has_code_change: false,
            commit_description: None,
            commit_ref: None,
        }
    }

    fn make_stored_comments(entries: &[(&str, &str, &str)]) -> HashMap<String, PrComment> {
        entries
            .iter()
            .map(|(node_id, author, body)| {
                (
                    (*node_id).to_owned(),
                    PrComment {
                        node_id: (*node_id).to_owned(),
                        comment_id: 1,
                        in_reply_to_id: None,
                        author: (*author).to_owned(),
                        body: (*body).to_owned(),
                        path: Some("src/main.rs".to_owned()),
                        line: Some(12),
                        created_at: "2026-01-01T00:00:00Z".to_owned(),
                        url: "https://github.com/owner/repo/pull/1/comments/1".to_owned(),
                        diff_hunk: None,
                    },
                )
            })
            .collect()
    }

    fn make_gh_comment(node_id: &str, login: &str) -> GitHubReviewComment {
        GitHubReviewComment {
            id: 1,
            node_id: node_id.to_owned(),
            in_reply_to_id: None,
            user: GitHubUser { login: login.to_owned() },
            body: "some comment".to_owned(),
            path: None,
            line: None,
            diff_hunk: None,
            created_at: "2026-01-15T10:00:00Z".to_owned(),
            html_url: "https://github.com/owner/repo/pull/1/comments/1".to_owned(),
        }
    }

    struct GhStub {
        dir: tempfile::TempDir,
        tools: Tools,
    }

    impl GhStub {
        fn new(script: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let gh = dir.path().join("gh");
            let log = dir.path().join("gh.log");
            let stdin_log = dir.path().join("gh.stdin");
            let body = format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\nprintf -- '---\\n' >> '{}'\n{script}\n",
                log.display(),
                log.display(),
            );
            std::fs::write(&gh, body).unwrap();
            std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
            let _ = stdin_log;
            let config = AppConfig {
                gh_path: Some(gh.to_string_lossy().into_owned()),
                ..Default::default()
            };
            Self { tools: Tools::new(&config, &PathResolver::default()), dir }
        }

        fn log(&self) -> String {
            std::fs::read_to_string(self.dir.path().join("gh.log")).unwrap_or_default()
        }
    }

    // ============================================================
    // DraftManager tests (ported from draft-manager.test.ts)
    // ============================================================

    #[test]
    fn draft_manager_adds_draft_with_comment_context() {
        let mut mgr = DraftManager::new();
        let stored = make_stored_comments(&[("IC_1", "reviewer", "Fix this")]);

        let (draft, inserted) = mgr.add_draft(
            make_post_body("IC_1"),
            "/workspace/test",
            &stored,
            "2026-04-01T00:00:00Z".into(),
        );
        assert!(inserted);
        assert!(!draft.id.is_empty());
        assert_eq!(draft.node_id, "IC_1");
        assert_eq!(draft.reply_text, "Thanks for the feedback!");
        assert_eq!(draft.status, DraftStatus::Pending);
        assert_eq!(draft.worktree_path, "/workspace/test");
        assert_eq!(draft.original_author.as_deref(), Some("reviewer"));
        assert_eq!(draft.original_body.as_deref(), Some("Fix this"));
        assert_eq!(draft.original_path.as_deref(), Some("src/main.rs"));
        assert_eq!(draft.original_line, Some(12));
    }

    #[test]
    fn draft_manager_skips_duplicate_for_same_workspace_and_node_id() {
        let mut mgr = DraftManager::new();
        let stored = HashMap::new();
        let body = make_post_body("IC_dup");

        let (d1, ins1) =
            mgr.add_draft(body.clone(), "/workspace/a", &stored, "2026-04-01T00:00:00Z".into());
        let (d2, ins2) =
            mgr.add_draft(body, "/workspace/a", &stored, "2026-04-01T00:01:00Z".into());

        assert!(ins1);
        assert!(!ins2);
        assert_eq!(d1.id, d2.id);
        assert_eq!(mgr.get_drafts("/workspace/a").len(), 1);
    }

    #[test]
    fn draft_manager_allows_same_node_id_in_different_workspaces() {
        let mut mgr = DraftManager::new();
        let stored = HashMap::new();
        let body = make_post_body("IC_same");

        mgr.add_draft(body.clone(), "/workspace/a", &stored, "2026-04-01T00:00:00Z".into());
        mgr.add_draft(body, "/workspace/b", &stored, "2026-04-01T00:00:00Z".into());

        assert_eq!(mgr.get_drafts("/workspace/a").len(), 1);
        assert_eq!(mgr.get_drafts("/workspace/b").len(), 1);
    }

    #[test]
    fn draft_manager_populates_code_change_fields() {
        let mut mgr = DraftManager::new();
        let body = DraftPostBody {
            node_id: "IC_code".into(),
            reply_text: "Fixed".into(),
            has_code_change: true,
            commit_description: Some("Fixed the bug".into()),
            commit_ref: Some("abc123".into()),
        };

        let (draft, inserted) =
            mgr.add_draft(body, "/workspace/test", &HashMap::new(), "2026-04-01T00:00:00Z".into());
        assert!(inserted);
        assert!(draft.has_code_change);
        assert_eq!(draft.commit_description.as_deref(), Some("Fixed the bug"));
        assert_eq!(draft.commit_ref.as_deref(), Some("abc123"));
    }

    #[test]
    fn draft_manager_filters_by_workspace_and_pending() {
        let mut mgr = DraftManager::new();
        let stored = HashMap::new();
        mgr.add_draft(make_post_body("IC_1"), "/workspace/a", &stored, "t".into());
        let (d2, _) = mgr.add_draft(make_post_body("IC_2"), "/workspace/a", &stored, "t".into());
        mgr.add_draft(make_post_body("IC_3"), "/workspace/b", &stored, "t".into());

        assert_eq!(mgr.get_drafts("/workspace/a").len(), 2);
        assert_eq!(mgr.get_drafts("/workspace/b").len(), 1);
        assert!(mgr.get_drafts("/workspace/unknown").is_empty());

        let approved = mgr.approve_draft(&d2.id).unwrap();
        assert_eq!(approved.status, DraftStatus::Approved);
        let pending = mgr.get_pending_drafts("/workspace/a");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].node_id, "IC_1");
    }

    #[test]
    fn draft_manager_status_transitions_edit_dismiss_and_clear() {
        let mut mgr = DraftManager::new();
        let stored = HashMap::new();
        let (d1, _) = mgr.add_draft(make_post_body("IC_1"), "/workspace/a", &stored, "t".into());
        let (d2, _) = mgr.add_draft(make_post_body("IC_2"), "/workspace/a", &stored, "t".into());
        mgr.add_draft(make_post_body("IC_3"), "/workspace/b", &stored, "t".into());

        assert!(mgr.approve_draft("nonexistent").is_none());
        assert!(mgr.get_draft_by_id("nonexistent").is_none());
        assert_eq!(mgr.get_draft_by_id(&d1.id).unwrap().id, d1.id);

        let edited = mgr.update_draft_text(&d1.id, "Updated reply").unwrap();
        assert_eq!(edited.reply_text, "Updated reply");

        let failed = mgr.mark_failed(&d1.id, "403 Forbidden").unwrap();
        assert_eq!(failed.status, DraftStatus::Failed);
        assert_eq!(failed.failure_message.as_deref(), Some("403 Forbidden"));

        let sent = mgr.mark_sent(&d1.id).unwrap();
        assert_eq!(sent.status, DraftStatus::Sent);
        assert!(sent.failure_message.is_none());

        assert!(!mgr.dismiss_draft("nonexistent"));
        assert!(mgr.dismiss_draft(&d2.id));
        assert_eq!(mgr.get_drafts("/workspace/a").len(), 1);

        assert!(mgr.clear("/workspace/a"));
        assert!(mgr.get_drafts("/workspace/a").is_empty());
        assert_eq!(mgr.get_drafts("/workspace/b").len(), 1);
    }

    // ============================================================
    // PRPoller pure tests (ported from pr-poller.test.ts)
    // ============================================================

    #[test]
    fn parse_comments_valid_invalid_empty_and_paginated() {
        let single = json!([{
            "id": 1,
            "node_id": "IC_abc",
            "user": { "login": "reviewer1" },
            "body": "Please fix this",
            "path": "src/main.ts",
            "line": 42,
            "diff_hunk": "@@ -1,3 +1,5 @@",
            "created_at": "2026-01-15T10:00:00Z",
            "html_url": "https://github.com/owner/repo/pull/1/comments/1"
        }])
        .to_string();

        let comments = parse_comments(&single);
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].node_id, "IC_abc");
        assert_eq!(comments[0].user.login, "reviewer1");
        assert_eq!(comments[0].body, "Please fix this");
        assert_eq!(comments[0].path.as_deref(), Some("src/main.ts"));
        assert_eq!(comments[0].line, Some(42));

        assert!(parse_comments("not json").is_empty());
        assert!(parse_comments(r#"{"key": "value"}"#).is_empty());
        assert!(parse_comments("").is_empty());
        assert!(parse_comments("[]").is_empty());

        // `gh api --paginate` concatenates JSON arrays across pages.
        let page2 = json!([{
            "id": 2,
            "node_id": "IC_def",
            "user": { "login": "reviewer2" },
            "body": "Second page",
            "created_at": "2026-01-15T11:00:00Z",
            "html_url": "https://github.com/owner/repo/pull/1/comments/2"
        }])
        .to_string();
        let paginated = parse_comments(&format!("{single}\n{page2}"));
        assert_eq!(paginated.len(), 2);
        assert_eq!(paginated[1].node_id, "IC_def");
    }

    #[test]
    fn filter_new_excludes_seen_own_and_resolved() {
        let comments = vec![
            make_gh_comment("seen", "reviewer"),
            make_gh_comment("mine", "me"),
            make_gh_comment("resolved", "reviewer"),
            make_gh_comment("new", "reviewer"),
        ];
        let seen = HashSet::from(["seen".to_owned()]);
        let resolved = HashSet::from(["resolved".to_owned()]);

        let result = filter_new(&comments, &seen, "me", &resolved);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].node_id, "new");

        let all_mine = vec![make_gh_comment("A", "me")];
        assert!(filter_new(&all_mine, &HashSet::new(), "me", &HashSet::new()).is_empty());
    }

    #[test]
    fn to_stored_comment_maps_all_and_optional_fields() {
        let full = GitHubReviewComment {
            id: 42,
            node_id: "IC_xyz".into(),
            in_reply_to_id: None,
            user: GitHubUser { login: "alice".into() },
            body: "Looks good".into(),
            path: Some("src/foo.ts".into()),
            line: Some(10),
            diff_hunk: Some("@@ -5,3 +5,5 @@".into()),
            created_at: "2026-03-01T12:00:00Z".into(),
            html_url: "https://github.com/owner/repo/pull/1/comments/42".into(),
        };
        let stored = to_stored_comment(&full);
        assert_eq!(stored.node_id, "IC_xyz");
        assert_eq!(stored.comment_id, 42);
        assert_eq!(stored.author, "alice");
        assert_eq!(stored.body, "Looks good");
        assert_eq!(stored.path.as_deref(), Some("src/foo.ts"));
        assert_eq!(stored.line, Some(10));
        assert_eq!(stored.diff_hunk.as_deref(), Some("@@ -5,3 +5,5 @@"));
        assert_eq!(stored.created_at, "2026-03-01T12:00:00Z");
        assert_eq!(stored.url, "https://github.com/owner/repo/pull/1/comments/42");

        let minimal = make_gh_comment("IC_a", "bob");
        let stored_min = to_stored_comment(&minimal);
        assert!(stored_min.path.is_none());
        assert!(stored_min.line.is_none());
        assert!(stored_min.diff_hunk.is_none());
    }

    #[test]
    fn parse_resolved_node_ids_handles_resolved_invalid_and_empty() {
        let response = json!({
            "data": {
                "repository": {
                    "pullRequest": {
                        "reviewThreads": {
                            "nodes": [
                                { "isResolved": true, "comments": { "nodes": [{ "id": "R1" }] } },
                                { "isResolved": false, "comments": { "nodes": [{ "id": "R2" }] } },
                                { "isResolved": true, "comments": { "nodes": [{ "id": "R3" }] } }
                            ]
                        }
                    }
                }
            }
        })
        .to_string();

        let ids = parse_resolved_node_ids(&response);
        assert_eq!(ids.len(), 2);
        assert!(ids.contains("R1"));
        assert!(ids.contains("R3"));
        assert!(!ids.contains("R2"));

        assert!(parse_resolved_node_ids("not json").is_empty());

        let empty = json!({
            "data": { "repository": { "pullRequest": { "reviewThreads": { "nodes": [] } } } }
        })
        .to_string();
        assert!(parse_resolved_node_ids(&empty).is_empty());
    }

    // ============================================================
    // Stand-in `gh` integration tests for polling and reply posting
    // ============================================================

    #[test]
    fn poll_and_approve_flow_with_stand_in_gh() {
        let stub = GhStub::new(
            r#"
case "$*" in
  "api user --jq .login")
    printf 'me\n'
    ;;
  "api repos/owner/repo/pulls/7/comments --paginate")
    cat <<'JSON'
[
  {"id":101,"node_id":"PRRC_1","user":{"login":"reviewer"},"body":"Handle nil","path":"src/lib.rs","line":14,"diff_hunk":"@@ -10,2 +10,3 @@","created_at":"2026-04-01T10:00:00Z","html_url":"https://github.com/owner/repo/pull/7#discussion_r101"},
  {"id":102,"node_id":"PRRC_own","user":{"login":"me"},"body":"My note","path":"src/lib.rs","line":20,"created_at":"2026-04-01T10:01:00Z","html_url":"https://github.com/owner/repo/pull/7#discussion_r102"},
  {"id":103,"node_id":"PRRC_resolved","user":{"login":"reviewer"},"body":"Old nit","path":"src/lib.rs","line":25,"created_at":"2026-04-01T10:02:00Z","html_url":"https://github.com/owner/repo/pull/7#discussion_r103"}
]
JSON
    ;;
  "api graphql "*)
    cat <<'JSON'
{"data":{"repository":{"pullRequest":{"reviewThreads":{"nodes":[
  {"isResolved":false,"comments":{"nodes":[{"id":"PRRC_1"}]}},
  {"isResolved":true,"comments":{"nodes":[{"id":"PRRC_resolved"}]}}
]}}}}}
JSON
    ;;
  "api repos/owner/repo/pulls/7/comments/101/replies --method POST --input -")
    cat > "$0.reply_body"
    printf '{"id":999}\n'
    ;;
  *)
    printf 'unexpected args: %s\n' "$*" >&2
    exit 1
    ;;
esac
"#,
        );

        let config = PrMonitorConfig {
            worktree_path: "/tmp/repo/ws-a".into(),
            pr_number: 7,
            pr_url: "https://github.com/owner/repo/pull/7".into(),
            owner: "owner".into(),
            repo: "repo".into(),
        };

        let mut store = PrMonitorStore::new();
        store.start_monitor(config.clone());

        // First poll fetches user + comments + resolved threads and emits only PRRC_1.
        let snap1 =
            fetch_poll_snapshot(&stub.tools, &config, store.current_user(&config.worktree_path))
                .unwrap();
        let new1 = store.apply_poll_snapshot(
            &config.worktree_path,
            config.pr_number,
            snap1,
            "2026-04-01T10:05:00Z".into(),
        );
        assert_eq!(new1.len(), 1);
        assert_eq!(new1[0].node_id, "PRRC_1");
        assert_eq!(new1[0].comment_id, 101);
        assert_eq!(store.get_last_poll(&config.worktree_path), Some("2026-04-01T10:05:00Z"));

        // Second poll sees no new comments and does not re-fetch current user.
        let snap2 =
            fetch_poll_snapshot(&stub.tools, &config, store.current_user(&config.worktree_path))
                .unwrap();
        assert!(snap2.current_user.is_none());
        let new2 = store.apply_poll_snapshot(
            &config.worktree_path,
            config.pr_number,
            snap2,
            "2026-04-01T10:06:00Z".into(),
        );
        assert!(new2.is_empty());

        // Draft received via basename fallback resolves to the full worktree path.
        let (ws, draft, inserted) = store
            .receive_draft(
                "ws-a",
                DraftPostBody {
                    node_id: "PRRC_1".into(),
                    reply_text: "Added nil guard.".into(),
                    has_code_change: true,
                    commit_description: Some("Guard nil input".into()),
                    commit_ref: Some("deadbeef".into()),
                },
                "2026-04-01T10:06:30Z".into(),
            )
            .unwrap();
        assert_eq!(ws, "/tmp/repo/ws-a");
        assert!(inserted);
        assert_eq!(draft.original_author.as_deref(), Some("reviewer"));
        assert_eq!(draft.original_body.as_deref(), Some("Handle nil"));

        // Approve posts the reply via `gh` and marks the draft Sent.
        let target = store.begin_approve_draft(&draft.id).unwrap();
        let posted = post_reply_to_github(
            &stub.tools,
            &target.owner,
            &target.repo,
            target.pr_number,
            target.comment_id,
            &target.reply_text,
        );
        let done = store.finish_approve_draft(&draft.id, posted).unwrap();
        assert_eq!(done.status, DraftStatus::Sent);

        let reply_body = std::fs::read_to_string(stub.dir.path().join("gh.reply_body")).unwrap();
        let parsed: Value = serde_json::from_str(&reply_body).unwrap();
        assert_eq!(parsed["body"], "Added nil guard.");
        assert!(stub.log().contains("repos/owner/repo/pulls/7/comments/101/replies"));
    }

    #[test]
    fn a_reply_that_was_being_posted_when_its_monitor_stopped_is_told_how_it_ended() {
        let post = |result: Result<(), String>| {
            let mut store = PrMonitorStore::new();
            let path = "/tmp/wt";
            store.start_monitor(PrMonitorConfig {
                worktree_path: path.into(),
                pr_number: 9,
                pr_url: "https://github.com/owner/repo/pull/9".into(),
                owner: "owner".into(),
                repo: "repo".into(),
            });
            let at = "2026-04-01T10:06:30Z".to_owned();
            let (_, draft, _) = store.receive_draft("wt", make_post_body("PRRC_1"), at).unwrap();
            store.drafts.approve_draft(&draft.id);
            let mut paused = store.paused_monitor(path).unwrap();
            store.stop_monitor(path);
            assert!(store.finish_approve_draft(&draft.id, result.clone()).is_none());
            assert!(!paused.finish_approve_draft("another", &result));
            assert!(paused.finish_approve_draft(&draft.id, &result));
            store.resume_monitor(paused);
            store.drafts.get_draft_by_id(&draft.id).unwrap().clone()
        };
        assert_eq!(post(Ok(())).status, DraftStatus::Sent);
        let failed = post(Err("no network".into()));
        assert_eq!(failed.status, DraftStatus::Failed);
        assert_eq!(failed.failure_message.as_deref(), Some("no network"));
    }

    #[test]
    fn invalid_owner_or_repo_is_refused_before_running_gh() {
        let stub = GhStub::new("exit 99");
        let err = fetch_review_comments(&stub.tools, "../bad", "repo", 1).unwrap_err();
        assert!(err.contains("Invalid repository owner"));
        assert!(stub.log().is_empty());
    }

    #[test]
    fn follow_up_review_comment_replies_target_root_in_reply_to_id() {
        let mut store = PrMonitorStore::new();
        let cfg = PrMonitorConfig {
            worktree_path: "/tmp/wt".into(),
            pr_number: 9,
            pr_url: "https://github.com/owner/repo/pull/9".into(),
            owner: "owner".into(),
            repo: "repo".into(),
        };
        store.start_monitor(cfg.clone());
        let follow_up = GitHubReviewComment {
            id: 205,
            node_id: "PRRC_followup".into(),
            in_reply_to_id: Some(200),
            user: GitHubUser { login: "reviewer".into() },
            body: "Can you also check edge case?".into(),
            path: Some("src/lib.rs".into()),
            line: Some(10),
            diff_hunk: None,
            created_at: "2026-04-01T12:00:00Z".into(),
            html_url: "https://github.com/owner/repo/pull/9#discussion_r205".into(),
        };
        store.apply_poll_snapshot(
            "/tmp/wt",
            9,
            PollSnapshot {
                current_user: Some("me".into()),
                comments: vec![follow_up],
                resolved_node_ids: HashSet::new(),
            },
            "2026-04-01T12:01:00Z".into(),
        );
        let (_, draft, _) = store
            .receive_draft(
                "/tmp/wt",
                make_post_body("PRRC_followup"),
                "2026-04-01T12:02:00Z".into(),
            )
            .unwrap();
        let target = store.begin_approve_draft(&draft.id).unwrap();
        assert_eq!(target.comment_id, 200);
    }
}
