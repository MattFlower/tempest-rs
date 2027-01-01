//! Watching a pull request on someone's behalf: telling the agent that
//! opened it about merge conflicts, failing checks, and review feedback
//! that needs addressing (auto-fix), merging it once it is ready, and
//! archiving its worktree once it is merged or closed.
//!
//! What each pull request is watched for is kept in `pr-watch.json`.
//! [`decide`] turns what GitHub says into what to do, and remembers what
//! it has already acted on, so that a poll repeated a minute later does
//! nothing twice. It runs no tools; the fetches here do, and block.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::Tools;
use super::checks;
use super::review::{self, Check, CheckState, Detail, DetailState, MergeMethod, Mergeable};
use crate::config::{Paths, PrDefaultsConfig, read_json, to_pretty_json, write_atomic};
use crate::time::parse_iso8601;
use crate::types::{UNCOMMITTED_CHANGES, VcsType};

/// How long a head must go without any checks before it is taken to have
/// none, and merged.
pub const QUIET_FOR_MS: u64 = 3 * 60 * 1000;

/// How much of a comment goes into a message to the agent.
const BODY_LIMIT: usize = 1200;

/// What one pull request is watched for, and what has been done about it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Watch {
    /// Tell the agent about merge conflicts, failing checks, and review
    /// feedback that needs addressing.
    pub auto_fix: bool,
    /// Merge once the checks pass and GitHub says it can be merged.
    pub merge_when_ready: bool,
    /// Archive the worktree once the pull request is merged or closed.
    pub auto_archive: bool,
    /// Left out of the Session panel's list.
    pub dismissed: bool,
    /// The agent (its terminal id) auto-fix tells.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// The worktree the pull request was opened from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    /// When auto-fix was turned on (ISO 8601).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix_since: Option<String>,
    /// Comments and reviews already sent, or passed over, by id.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub handled: BTreeSet<String>,
    /// The failures last reported: the head commit and the failing checks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reported_failures: Option<String>,
    /// Individual check runs already sent by auto-fix (keys from `checks::check_run_key`).
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub reported_check_runs: BTreeSet<String>,
    /// Individual check runs sent manually from PR Review's Checks panel
    /// (keys from `checks::check_run_key`), so auto-fix does not resend them.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub manually_sent_check_runs: BTreeSet<String>,
    /// Bounded LRU list of commit heads with recorded check-run receipts so
    /// delayed polls for an older commit never erase a newer commit's receipts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub check_run_heads: Vec<String>,
    /// The merge conflict last reported: the head commit and base branch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reported_conflict: Option<String>,
    /// The head commit a merge was last tried at.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge_tried: Option<String>,
    /// A head seen ready with no checks on it at all. CI may not have
    /// reported on a new commit yet, so it is merged only if the next
    /// poll still sees it that way.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quiet_head: Option<String>,
    /// When [`Watch::quiet_head`] was first seen so (ms since the epoch).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quiet_since: Option<u64>,
    /// Merged or closed, and dealt with.
    pub finished: bool,
    /// User (or worktree removal) explicitly turned off watch options for this
    /// pull request, so PR defaults will not re-enable them without hiding the
    /// pull request from the Session panel.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub defaults_opted_out: bool,
    /// It was taken for a worktree's own and let go of as another repository's:
    /// PR defaults are not for it until a worktree has it for its own.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub let_go: bool,
    /// The head commit for which Tempest's Merge when ready succeeded
    /// (`gh pr merge` returned success), awaiting confirmation that GitHub
    /// transitioned the pull request to merged so the session can be informed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_merged_head: Option<String>,
    /// Whether the session has already been informed that this auto-merged
    /// pull request was merged (or no live session could be informed).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub merge_notified: bool,
}

impl Watch {
    /// Whether anything needs GitHub to be asked about this one.
    pub fn is_active(&self) -> bool {
        !self.finished && (self.auto_fix || self.merge_when_ready || self.auto_archive)
    }

    /// True when this entry holds only manual check-send receipts and no
    /// explicit user watch choice (so PR defaults can still apply).
    pub fn is_receipt_only(&self) -> bool {
        !self.auto_fix
            && !self.merge_when_ready
            && !self.auto_archive
            && !self.dismissed
            && !self.finished
            && !self.defaults_opted_out
            && !self.merge_notified
            && self.auto_merged_head.is_none()
            && self.fix_since.is_none()
            && self.agent_id.is_none()
            && self.worktree_path.is_none()
    }

    /// Turn auto-fix on and clear what was previously reported so that any
    /// conflicts, failing checks, or unaddressed comments/reviews on the
    /// pull request are checked at once.
    pub fn enable_auto_fix(&mut self, agent_id: Option<String>, now_iso: String) {
        self.auto_fix = true;
        self.finished = false;
        self.agent_id = agent_id.or_else(|| self.agent_id.take());
        self.fix_since = Some(now_iso);
        self.reported_failures = None;
        self.reported_check_runs.clear();
        self.reported_conflict = None;
        self.handled.clear();
    }

    /// Record that a [`Action::Tell`] reached the agent.
    pub fn delivered(&mut self, delivery: &Delivery) {
        self.handled.extend(delivery.handled.iter().cloned());
        if let Some(failures) = &delivery.failures {
            self.reported_failures = Some(failures.clone());
        }
        if !delivery.check_runs.is_empty() {
            for key in &delivery.check_runs {
                self.reported_check_runs.insert(key.clone());
                self.touch_check_run_head(checks::check_run_key_head(key));
            }
        }
        if let Some(conflict) = &delivery.conflict {
            self.reported_conflict = Some(conflict.clone());
        }
    }

    /// Whether auto-fix has already sent this specific check run on `head_oid`.
    pub fn was_auto_fix_reported(&self, head_oid: &str, check: &Check) -> bool {
        let key = checks::check_run_key(head_oid, check);
        if self.reported_check_runs.contains(&key) {
            return true;
        }
        // Fallback for legacy `pr-watch.json` files written before per-run tracking.
        if self.reported_check_runs.is_empty()
            && let Some(legacy) = &self.reported_failures
            && let Some((oid, names)) = legacy.split_once(' ')
            && oid == head_oid
        {
            return names.split(',').any(|name| name == check.name);
        }
        false
    }

    /// Whether the user manually sent this specific check run on `head_oid`.
    pub fn was_manually_sent(&self, head_oid: &str, check: &Check) -> bool {
        let key = checks::check_run_key(head_oid, check);
        self.manually_sent_check_runs.contains(&key)
    }

    /// Whether this check run was already sent either by auto-fix or manually.
    pub fn check_already_reported(&self, head_oid: &str, check: &Check) -> bool {
        self.was_auto_fix_reported(head_oid, check) || self.was_manually_sent(head_oid, check)
    }

    /// Record check runs sent manually from PR Review so auto-fix skips them.
    /// Retains a bounded multi-head history so delayed polls or out-of-order
    /// completions from an older commit never erase a newer commit's receipts.
    pub fn record_manual_check_runs(&mut self, run_keys: &[String]) {
        for key in run_keys {
            self.manually_sent_check_runs.insert(key.clone());
            self.touch_check_run_head(checks::check_run_key_head(key));
        }
    }

    fn touch_check_run_head(&mut self, head: &str) {
        const MAX_RETAINED_HEADS: usize = 8;
        if head.is_empty() {
            return;
        }
        self.check_run_heads.retain(|h| h != head);
        self.check_run_heads.push(head.to_owned());
        while self.check_run_heads.len() > MAX_RETAINED_HEADS {
            let oldest = self.check_run_heads.remove(0);
            self.reported_check_runs.retain(|k| checks::check_run_key_head(k) != oldest);
            self.manually_sent_check_runs.retain(|k| checks::check_run_key_head(k) != oldest);
        }
    }

    /// Migrate a legacy `reported_failures` entry for `head_oid` into concrete
    /// `reported_check_runs` keys so later newly-failing checks on the same
    /// commit do not lose earlier receipts.
    fn migrate_legacy_reported_failures(&mut self, head_oid: &str, failing: &[&Check]) {
        if !self.reported_check_runs.is_empty() {
            return;
        }
        let Some(legacy) = &self.reported_failures else {
            return;
        };
        let Some((oid, names)) = legacy.split_once(' ') else {
            return;
        };
        if oid != head_oid {
            return;
        }
        let legacy_names: BTreeSet<&str> = names.split(',').collect();
        for check in failing {
            if legacy_names.contains(check.name.as_str()) {
                self.reported_check_runs.insert(checks::check_run_key(head_oid, check));
            }
        }
    }

    /// A watch for a pull request first seen, as Settings has it, when
    /// [`takes_defaults`] says so.
    pub fn from_defaults(
        defaults: &PrDefaultsConfig,
        agent_id: Option<String>,
        worktree_path: Option<String>,
        now_iso: String,
    ) -> Watch {
        let mut watch = Watch {
            merge_when_ready: defaults.merge_when_ready == Some(true),
            auto_archive: defaults.auto_archive == Some(true),
            worktree_path,
            ..Watch::default()
        };
        if defaults.auto_fix == Some(true) {
            watch.enable_auto_fix(agent_id, now_iso);
        } else if watch.merge_when_ready {
            watch.agent_id = agent_id;
        }
        watch
    }

    /// Record that the session has been informed of the auto-merge (or that no
    /// live session was reachable) so it is not notified again.
    pub fn mark_merge_notified(&mut self) {
        self.merge_notified = true;
        self.auto_merged_head = None;
    }

    /// Nothing more is to be done about it.
    pub fn finish(&mut self) {
        self.finished = true;
        self.auto_merged_head = None;
        self.handled.clear();
    }
}

/// Every watched pull request, by address.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WatchStore {
    path: PathBuf,
    pub prs: BTreeMap<String, Watch>,
}

/// Normalize the `owner/repo` casing of an exact
/// `https://github.com/<owner>/<repo>/pull/<number>` store key without coercing
/// suffixed, extra-path, or malformed strings into a real pull request's key.
fn watch_key(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    if !scheme.eq_ignore_ascii_case("https") {
        return url.to_owned();
    }
    let Some((host, path)) = rest.split_once('/') else {
        return url.to_owned();
    };
    if !host.eq_ignore_ascii_case("github.com") || path.contains(['?', '#']) {
        return url.to_owned();
    }
    let path = path.strip_suffix('/').unwrap_or(path);
    let mut parts = path.split('/');
    let (Some(owner), Some(repo), Some("pull"), Some(num_str), None) =
        (parts.next(), parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return url.to_owned();
    };
    let Ok(number) = num_str.parse::<u64>() else {
        return url.to_owned();
    };
    if number.to_string() != num_str || review::invalid_ref(owner, repo, number).is_some() {
        return url.to_owned();
    }
    format!(
        "https://github.com/{}/{}/pull/{number}",
        owner.to_ascii_lowercase(),
        repo.to_ascii_lowercase()
    )
}

fn duplicate_watch_tier(watch: &Watch) -> u8 {
    if watch.is_active() {
        3
    } else if !watch.is_receipt_only() && !watch.finished {
        2
    } else if watch.finished {
        1
    } else {
        0
    }
}

fn prefer_candidate_watch(
    existing: &Watch,
    existing_is_canonical: bool,
    candidate: &Watch,
    candidate_is_canonical: bool,
) -> bool {
    let existing_tier = duplicate_watch_tier(existing);
    let candidate_tier = duplicate_watch_tier(candidate);
    if candidate_tier != existing_tier {
        return candidate_tier > existing_tier;
    }
    match (&existing.fix_since, &candidate.fix_since) {
        (Some(a), Some(b)) if a != b => return is_before(a, b),
        (None, Some(_)) => return true,
        (Some(_), None) => return false,
        _ => {}
    }
    candidate_is_canonical && !existing_is_canonical
}

fn merge_duplicate_watch(
    into: &mut Watch,
    into_is_canonical: &mut bool,
    mut other: Watch,
    other_is_canonical: bool,
) {
    let dismissed = into.dismissed || other.dismissed;
    let defaults_opted_out = into.defaults_opted_out || other.defaults_opted_out;
    let let_go = into.let_go || other.let_go;
    if prefer_candidate_watch(into, *into_is_canonical, &other, other_is_canonical) {
        std::mem::swap(into, &mut other);
        *into_is_canonical = other_is_canonical;
    }
    for key in other.manually_sent_check_runs {
        let head = checks::check_run_key_head(&key).to_owned();
        into.manually_sent_check_runs.insert(key);
        into.touch_check_run_head(&head);
    }
    if other.merge_notified {
        into.mark_merge_notified();
    } else if into.auto_merged_head.is_none() && !into.merge_notified && into.merge_when_ready {
        into.auto_merged_head = other.auto_merged_head;
    }
    if defaults_opted_out {
        into.defaults_opted_out = true;
    }
    into.let_go = let_go;
    if dismissed {
        into.dismissed = true;
        into.auto_fix = false;
        into.merge_when_ready = false;
        into.auto_archive = false;
        into.auto_merged_head = None;
    }
}

impl WatchStore {
    pub fn file(paths: &Paths) -> PathBuf {
        paths.root().join("pr-watch.json")
    }

    /// Normalize a pull request URL using the exact key policy used by
    /// [`WatchStore::load`], [`WatchStore::get`], and [`WatchStore::entry`].
    pub fn store_key(url: &str) -> String {
        watch_key(url)
    }

    /// An empty store that saves to `path`.
    pub fn empty(path: PathBuf) -> WatchStore {
        WatchStore { path, prs: BTreeMap::new() }
    }

    /// The store at `path`; empty when the file is missing or unreadable.
    pub fn load(path: PathBuf) -> WatchStore {
        let raw: BTreeMap<String, Watch> = read_json(&path)
            .and_then(|value| serde_json::from_value(value["prs"].clone()).ok())
            .unwrap_or_default();
        let mut merged: BTreeMap<String, (bool, Watch)> = BTreeMap::new();
        for (url, watch) in raw {
            let key = watch_key(&url);
            let is_canonical = url == key;
            match merged.get_mut(&key) {
                Some((existing_canonical, existing)) => {
                    merge_duplicate_watch(existing, existing_canonical, watch, is_canonical);
                }
                None => {
                    merged.insert(key, (is_canonical, watch));
                }
            }
        }
        let prs = merged.into_iter().map(|(k, (_, w))| (k, w)).collect();
        WatchStore { path, prs }
    }

    pub fn save(&self) -> std::io::Result<()> {
        write_atomic(&self.path, &to_pretty_json(&serde_json::json!({ "prs": self.prs })))
    }

    pub fn get(&self, url: &str) -> Watch {
        let key = watch_key(url);
        self.prs.get(&key).cloned().unwrap_or_default()
    }

    pub fn entry(&mut self, url: &str) -> &mut Watch {
        self.prs.entry(watch_key(url)).or_default()
    }
}

/// Whether a pull request Tempest has not watched before is to be watched
/// as Settings says from the start: it is open (or a draft), it is the signed-in
/// user's own, and it was opened after the defaults were turned on, so
/// that turning them on does not reach back to pull requests already
/// open.
pub fn takes_defaults(defaults: &PrDefaultsConfig, detail: &Detail, viewer: Option<&str>) -> bool {
    let opened_since = matches!(
        (defaults.since.as_deref().and_then(parse_iso8601), parse_iso8601(&detail.created_at)),
        (Some(since), Some(created)) if created >= since
    );
    defaults.any_on()
        && opened_since
        && matches!(detail.state, DetailState::Open | DetailState::Draft)
        && viewer.is_some_and(|viewer| viewer.eq_ignore_ascii_case(&detail.author))
}

/// One comment in a review thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadComment {
    pub id: String,
    pub author: String,
    /// A member or collaborator of the repository, or an app installed
    /// on it: someone whose word may be passed to the agent.
    pub trusted: bool,
    pub body: String,
}

/// A review thread on a line of the diff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Thread {
    pub resolved: bool,
    /// The lines it was left on have changed since.
    pub outdated: bool,
    pub path: Option<String>,
    pub line: Option<u64>,
    pub comments: Vec<ThreadComment>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemarkKind {
    /// A comment on the conversation.
    Comment,
    /// A submitted review's own text.
    Review,
    ChangesRequested,
}

/// A comment on the conversation, or the text of a review.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Remark {
    pub id: String,
    pub author: String,
    pub author_is_bot: bool,
    /// As for [`ThreadComment::trusted`].
    pub trusted: bool,
    pub body: String,
    /// ISO 8601.
    pub created_at: String,
    pub kind: RemarkKind,
}

/// What reviewers have said on a pull request.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Feedback {
    pub threads: Vec<Thread>,
    pub remarks: Vec<Remark>,
    /// Latest `APPROVED` review timestamp (`submittedAt`) per reviewer login
    /// (lowercased), used to tell when an earlier review was superseded.
    pub approved_at: BTreeMap<String, String>,
}

/// The GraphQL query for a pull request's threads, comments and reviews.
fn feedback_query(owner: &str, repo: &str, number: u64) -> String {
    let author = "author { login __typename } authorAssociation";
    // The newest of each, so that the latest word is never past the end.
    format!(
        "query {{ repository(owner: {}, name: {}) {{ pullRequest(number: {number}) {{ \
         reviewThreads(last: 100) {{ nodes {{ isResolved isOutdated path line \
         comments(last: 50) {{ nodes {{ id {author} body }} }} }} }} \
         comments(last: 50) {{ nodes {{ id {author} body createdAt }} }} \
         reviews(last: 50) {{ nodes {{ id {author} body state submittedAt }} }} }} }} }}",
        Value::String(owner.to_owned()),
        Value::String(repo.to_owned()),
    )
}

/// Read the answer to [`feedback_query`]. `None` when it is not one.
pub fn parse_feedback(response: &str) -> Option<Feedback> {
    let data: Value = serde_json::from_str(response).ok()?;
    let pr = data["data"]["repository"]["pullRequest"].as_object()?;
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let nodes = |value: &Value| value["nodes"].as_array().cloned().unwrap_or_default();
    let is_bot = |node: &Value| node["author"]["__typename"].as_str() == Some("Bot");
    let trusted = |node: &Value| {
        is_bot(node)
            || matches!(
                node["authorAssociation"].as_str(),
                Some("OWNER" | "MEMBER" | "COLLABORATOR")
            )
    };
    let threads = nodes(&pr["reviewThreads"])
        .iter()
        .map(|thread| Thread {
            resolved: thread["isResolved"].as_bool() == Some(true),
            outdated: thread["isOutdated"].as_bool() == Some(true),
            path: thread["path"].as_str().map(str::to_owned),
            line: thread["line"].as_u64(),
            comments: nodes(&thread["comments"])
                .iter()
                .map(|comment| ThreadComment {
                    id: text(&comment["id"]),
                    author: text(&comment["author"]["login"]),
                    trusted: trusted(comment),
                    body: text(&comment["body"]),
                })
                .collect(),
        })
        .collect();
    let remark = |node: &Value, kind: RemarkKind, at: &str| Remark {
        id: text(&node["id"]),
        author: text(&node["author"]["login"]),
        author_is_bot: is_bot(node),
        trusted: trusted(node),
        body: text(&node["body"]),
        created_at: text(&node[at]),
        kind,
    };
    let mut remarks: Vec<Remark> = nodes(&pr["comments"])
        .iter()
        .map(|node| remark(node, RemarkKind::Comment, "createdAt"))
        .collect();
    let mut approved_at: BTreeMap<String, String> = BTreeMap::new();
    for node in nodes(&pr["reviews"]) {
        let kind = match node["state"].as_str() {
            Some("CHANGES_REQUESTED") => RemarkKind::ChangesRequested,
            Some("APPROVED") => {
                // An approval asks for nothing, and supersedes earlier reviews
                // from the same reviewer.
                let author = text(&node["author"]["login"]).to_ascii_lowercase();
                let at = text(&node["submittedAt"]);
                if !author.is_empty() && !at.is_empty() {
                    let entry = approved_at.entry(author).or_default();
                    if entry.is_empty() || is_before(entry, &at) {
                        *entry = at;
                    }
                }
                continue;
            }
            // A pending or dismissed review no longer counts.
            Some("PENDING" | "DISMISSED") => continue,
            _ => RemarkKind::Review,
        };
        remarks.push(remark(&node, kind, "submittedAt"));
    }
    Some(Feedback { threads, remarks, approved_at })
}

pub fn fetch_feedback(
    tools: &Tools,
    owner: &str,
    repo: &str,
    number: u64,
) -> Result<Feedback, String> {
    if let Some(invalid) = review::invalid_ref(owner, repo, number) {
        return Err(invalid.to_owned());
    }
    let query = format!("query={}", feedback_query(owner, repo, number));
    let output = review::gh(tools, &["api", "graphql", "-f", &query])?;
    if output.code != 0 {
        return Err(review::gh_error(&output, "Could not read the review comments."));
    }
    parse_feedback(&output.stdout).ok_or_else(|| "Could not read the review comments.".to_owned())
}

/// The way of merging the repository allows that is tried first:
/// squash, then a merge commit, then rebase.
pub fn parse_merge_method(stdout: &str) -> Option<MergeMethod> {
    let raw: Value = serde_json::from_str(stdout).ok()?;
    let allowed = |key: &str| raw[key].as_bool() == Some(true);
    [
        ("squashMergeAllowed", MergeMethod::Squash),
        ("mergeCommitAllowed", MergeMethod::Merge),
        ("rebaseMergeAllowed", MergeMethod::Rebase),
    ]
    .into_iter()
    .find_map(|(key, method)| allowed(key).then_some(method))
}

pub fn merge_method(tools: &Tools, owner: &str, repo: &str) -> MergeMethod {
    let slug = format!("{owner}/{repo}");
    let fields = "squashMergeAllowed,mergeCommitAllowed,rebaseMergeAllowed";
    review::gh(tools, &["repo", "view", &slug, "--json", fields])
        .ok()
        .filter(|output| output.code == 0)
        .and_then(|output| parse_merge_method(&output.stdout))
        .unwrap_or(MergeMethod::Squash)
}

/// What a poll calls for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Type this into the agent's terminal; once it is there, pass the
    /// delivery to [`Watch::delivered`]. Until then the news stays news.
    Tell { message: String, delivery: Delivery },
    /// Inform the agent session that Tempest's auto-merge (`Merge when ready`)
    /// merged the pull request. Once delivered (or found already recorded in
    /// the target's scoped inbox after a restart, or permanently unreachable),
    /// call [`Watch::mark_merge_notified`].
    NotifyMerged { message: String },
    /// Merge, if the head is still this commit.
    Merge { head_oid: String },
    /// Archive the worktree; delete its branch only after a merge. Once
    /// that is done, or can never be, call [`Watch::finish`].
    Archive { delete_branch: bool },
}

/// What a message to the agent tells, to be remembered once it is told.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Delivery {
    /// Comment and review ids.
    pub handled: Vec<String>,
    /// The failures key, for [`Watch::reported_failures`].
    pub failures: Option<String>,
    /// Individual check run keys sent in this delivery.
    pub check_runs: Vec<String>,
    /// The conflict key, for [`Watch::reported_conflict`].
    pub conflict: Option<String>,
}

fn is_before(a: &str, b: &str) -> bool {
    match (parse_iso8601(a), parse_iso8601(b)) {
        (Some(a), Some(b)) => a < b,
        _ => a < b,
    }
}

fn short(oid: &str) -> &str {
    &oid[..oid.len().min(7)]
}

fn clip(body: &str) -> String {
    let body = body.trim();
    if body.chars().count() <= BODY_LIMIT {
        return body.to_owned();
    }
    let clipped: String = body.chars().take(BODY_LIMIT).collect();
    format!("{clipped}…")
}

/// Wrap `text` in a CommonMark inline code span using a backtick fence longer
/// than any consecutive backtick run in `text`, preserving literal backticks.
fn inline_code_span(text: &str) -> String {
    let mut max_run = 0usize;
    let mut run = 0usize;
    for ch in text.chars() {
        if ch == '`' {
            run += 1;
            max_run = max_run.max(run);
        } else {
            run = 0;
        }
    }
    let fence = "`".repeat(max_run + 1);
    if text.starts_with('`') || text.ends_with('`') {
        format!("{fence} {text} {fence}")
    } else {
        format!("{fence}{text}{fence}")
    }
}

/// Format the message sent to an agent session once Tempest's auto-merge
/// (`Merge when ready`) has merged its pull request.
pub fn format_auto_merged_message(detail: &Detail) -> String {
    let number = detail.number;
    let url = checks::safe_http_url(&detail.url).unwrap_or("");
    let url_part = if url.is_empty() { String::new() } else { format!(" ({url})") };
    let base = checks::sanitize_inline(&detail.base_ref_name);
    let base_part =
        if base.is_empty() { String::new() } else { format!(" into {}", inline_code_span(&base)) };
    format!("[Tempest auto-merge] Pull request #{number}{url_part} has been merged{base_part}.")
}

/// Decide what to do about a pull request now (`now_ms`, since the
/// epoch), given what GitHub says about it and who `gh` is signed in as.
/// Records what it decides in `watch`, so that the same news is not acted
/// on twice. Feedback is left alone while who is signed in is not known:
/// the agent's own words could not be told from a reviewer's.
pub fn decide(
    watch: &mut Watch,
    detail: &Detail,
    feedback: Option<&Feedback>,
    viewer: Option<&str>,
    now_ms: u64,
) -> Vec<Action> {
    let mut actions = Vec::new();
    if watch.finished {
        return actions;
    }
    if matches!(detail.state, DetailState::Merged | DetailState::Closed) {
        if detail.state == DetailState::Merged
            && watch.merge_when_ready
            && !watch.merge_notified
            && let Some(head) = watch.auto_merged_head.as_deref()
        {
            if detail.head_ref_oid.is_empty() {
                return actions;
            }
            if head.eq_ignore_ascii_case(&detail.head_ref_oid) {
                actions.push(Action::NotifyMerged { message: format_auto_merged_message(detail) });
                return actions;
            }
        }
        watch.auto_merged_head = None;
        if watch.auto_archive {
            actions.push(Action::Archive { delete_branch: detail.state == DetailState::Merged });
        } else {
            watch.finish();
        }
        return actions;
    }
    if watch.auto_merged_head.as_deref().is_some_and(|head| {
        !detail.head_ref_oid.is_empty() && !head.eq_ignore_ascii_case(&detail.head_ref_oid)
    }) {
        watch.auto_merged_head = None;
    }
    let pending = detail.checks.iter().any(|check| check.state == CheckState::Pending);
    let failing: Vec<_> =
        detail.checks.iter().filter(|check| check.state == CheckState::Failure).collect();
    let slug = format!("{}/{}", detail.owner, detail.repo);
    let number = detail.number;

    if detail.mergeable == Mergeable::Conflicting
        && watch.merge_tried.as_deref() == Some(detail.head_ref_oid.as_str())
    {
        watch.merge_tried = None;
    }

    if watch.auto_fix {
        let conflict = match detail.mergeable {
            Mergeable::Conflicting => {
                let key = format!("{} {}", detail.head_ref_oid, detail.base_ref_name);
                (watch.reported_conflict.as_deref() != Some(key.as_str())).then_some(key)
            }
            Mergeable::Mergeable => {
                watch.reported_conflict = None;
                None
            }
            Mergeable::Unknown => None,
        };
        // Failures are told once the checks have all finished, so that
        // one message covers the commit. Check runs already sent by auto-fix
        // or manually from PR Review are skipped. Receipts are kept in a
        // bounded per-head history so a delayed poll (including an older
        // all-green snapshot) can never erase a newer head's receipts.
        let (unreported_failing, failures, check_runs) = if failing.is_empty() && !pending {
            if watch
                .reported_failures
                .as_deref()
                .and_then(|legacy| legacy.split_once(' '))
                .is_some_and(|(oid, _)| oid == detail.head_ref_oid)
            {
                watch.reported_failures = None;
            }
            (Vec::new(), None, Vec::new())
        } else if !failing.is_empty() && !pending {
            watch.migrate_legacy_reported_failures(&detail.head_ref_oid, &failing);
            let unreported: Vec<&Check> = failing
                .iter()
                .copied()
                .filter(|check| !watch.check_already_reported(&detail.head_ref_oid, check))
                .collect();
            if unreported.is_empty() {
                (Vec::new(), None, Vec::new())
            } else {
                let mut names: Vec<&str> =
                    failing.iter().map(|check| check.name.as_str()).collect();
                names.sort_unstable();
                let key = format!("{} {}", detail.head_ref_oid, names.join(","));
                let run_keys: Vec<String> = unreported
                    .iter()
                    .map(|check| checks::check_run_key(&detail.head_ref_oid, check))
                    .collect();
                (unreported, Some(key), run_keys)
            }
        } else {
            (Vec::new(), None, Vec::new())
        };
        let (feedback_items, handled) = match (feedback, viewer) {
            (Some(feedback), Some(viewer)) => new_feedback(watch, feedback, viewer),
            _ => (Vec::new(), Vec::new()),
        };

        let has_conflict = conflict.is_some();
        let has_failures = !unreported_failing.is_empty();
        let has_feedback = !feedback_items.is_empty();
        let sections =
            usize::from(has_conflict) + usize::from(has_failures) + usize::from(has_feedback);
        if sections > 0 {
            let url = checks::safe_http_url(&detail.url).unwrap_or("");
            let base = if detail.base_ref_name.is_empty() {
                "the base branch".to_owned()
            } else {
                format!("`{}`", detail.base_ref_name)
            };
            let message = if sections == 1 {
                if has_conflict {
                    format!(
                        "[Tempest auto-fix] Pull request #{number} ({url}) at {} has merge conflicts with {base}.\n\
                         Update this branch from {base}, resolve the conflicts, and push.",
                        short(&detail.head_ref_oid),
                    )
                } else if has_failures {
                    checks::format_auto_fix_failures_message(detail, &unreported_failing)
                } else {
                    let mut message = format!(
                        "[Tempest auto-fix] New review feedback on pull request #{number} ({url}):\n",
                    );
                    for item in &feedback_items {
                        message.push_str(&format!("\n- {item}"));
                    }
                    message.push_str(
                        "\n\nMake the changes that should be made and push. Reply on a thread (`gh api`) where a change is not the answer.",
                    );
                    message
                }
            } else {
                let mut message = format!(
                    "[Tempest auto-fix] Pull request #{number} ({url}) at {} needs attention:\n",
                    short(&detail.head_ref_oid),
                );
                if has_conflict {
                    message.push_str(&format!(
                        "\nMerge conflicts:\n- This branch has merge conflicts with {base}. Update from {base} and resolve the conflicts.\n"
                    ));
                }
                if has_failures {
                    message.push_str(&format!(
                        "\nFailed check{} ({}):\n",
                        if unreported_failing.len() == 1 { "" } else { "s" },
                        unreported_failing.len(),
                    ));
                    checks::push_check_bullets(&mut message, &unreported_failing);
                    message.push_str(&format!(
                        "Find out why (`gh pr checks {number} --repo {slug}`, `gh run view <run-id> --repo {slug} --log-failed`) and fix it.\n"
                    ));
                }
                if has_feedback {
                    message.push_str("\nReview feedback:\n");
                    for item in &feedback_items {
                        message.push_str(&format!("- {item}\n"));
                    }
                    message.push_str(
                        "Reply on a thread (`gh api`) where a change is not the answer.\n",
                    );
                }
                message.push_str("\nAddress the above and push.");
                message
            };
            let delivery = Delivery { handled, failures, check_runs, conflict };
            actions.push(Action::Tell { message, delivery });
        }
    }

    let head = detail.head_ref_oid.as_str();
    if watch.merge_when_ready
        && detail.state == DetailState::Open
        && !pending
        && failing.is_empty()
        && detail.mergeable == Mergeable::Mergeable
        && !matches!(
            detail.review_decision.as_deref(),
            Some("CHANGES_REQUESTED" | "REVIEW_REQUIRED")
        )
        && review::is_commit_oid(head)
        && watch.merge_tried.as_deref() != Some(head)
    {
        // No checks yet may only mean CI has not seen the commit: it has
        // to stay that way a while.
        let quiet_enough = if !detail.checks.is_empty() {
            true
        } else if watch.quiet_head.as_deref() != Some(head) || watch.quiet_since.is_none() {
            watch.quiet_head = Some(head.to_owned());
            watch.quiet_since = Some(now_ms);
            false
        } else {
            watch.quiet_since.is_some_and(|since| now_ms.saturating_sub(since) >= QUIET_FOR_MS)
        };
        if quiet_enough {
            watch.merge_tried = Some(head.to_owned());
            actions.push(Action::Merge { head_oid: head.to_owned() });
        }
    }
    actions
}

/// The feedback not yet handled, each as a line for the agent, and the
/// ids those lines tell. What is passed over is marked handled at once.
fn new_feedback(
    watch: &mut Watch,
    feedback: &Feedback,
    viewer: &str,
) -> (Vec<String>, Vec<String>) {
    let mine = |author: &str| viewer.eq_ignore_ascii_case(author);
    let mut items = Vec::new();
    let mut told = Vec::new();
    for thread in &feedback.threads {
        let Some(last) = thread.comments.last() else {
            continue;
        };
        if thread.resolved || thread.outdated || watch.handled.contains(&last.id) {
            continue;
        }
        // What the signed-in account wrote is the agent's own (or the
        // person's, which cannot be told apart), and needs no telling.
        // Anyone outside the repository is not passed on: they could
        // steer the agent.
        if mine(&last.author) || !last.trusted {
            watch.handled.insert(last.id.clone());
            continue;
        }
        told.push(last.id.clone());
        let place = match (&thread.path, thread.line) {
            (Some(path), Some(line)) => format!("{path}:{line}"),
            (Some(path), None) => path.clone(),
            _ => "a thread".to_owned(),
        };
        let earlier = if thread.comments.len() > 1 {
            format!(" (reply in a thread of {})", thread.comments.len())
        } else {
            String::new()
        };
        items.push(format!("{place}, {}{earlier}: {}", last.author, clip(&last.body)));
    }
    for remark in &feedback.remarks {
        if watch.handled.contains(&remark.id) {
            continue;
        }
        let superseded = matches!(remark.kind, RemarkKind::Review | RemarkKind::ChangesRequested)
            && feedback
                .approved_at
                .get(&remark.author.to_ascii_lowercase())
                .is_some_and(|at| is_before(&remark.created_at, at));
        // Plain comments from bots are mostly reports (coverage, previews);
        // reviews from them are reviews.
        let skip = remark.body.trim().is_empty()
            || mine(&remark.author)
            || superseded
            || (remark.author_is_bot && remark.kind == RemarkKind::Comment)
            || !remark.trusted;
        if skip {
            watch.handled.insert(remark.id.clone());
            continue;
        }
        told.push(remark.id.clone());
        let what = match remark.kind {
            RemarkKind::Comment => "comment",
            RemarkKind::Review => "review",
            RemarkKind::ChangesRequested => "review, changes requested",
        };
        items.push(format!("{} ({what}): {}", remark.author, clip(&remark.body)));
    }
    (items, told)
}

/// Everything a poll needs from GitHub about one pull request.
pub fn fetch(
    tools: &Tools,
    owner: &str,
    repo: &str,
    number: u64,
    with_feedback: bool,
) -> Result<(Detail, Option<Feedback>), String> {
    let detail = review::fetch_bare_detail(tools, owner, repo, number)?;
    let feedback =
        if with_feedback && matches!(detail.state, DetailState::Open | DetailState::Draft) {
            // The checks are still worth acting on without the comments.
            fetch_feedback(tools, owner, repo, number).ok()
        } else {
            None
        };
    Ok((detail, feedback))
}

/// Why a worktree is not archived when looking for unsaved work failed.
pub const UNSURE: &str = "it could not be told whether it has unsaved work";

/// Why a worktree is not archived when it is no longer on the pull request's
/// branch.
pub const OTHER_BRANCH: &str = "it is no longer on the pull request's branch";

/// Why archiving a worktree would lose work, if it would: it is no longer on
/// the pull request's branch, has changes not committed, or has commits that
/// are not in the pull request's head (which deleting the branch would drop).
/// `None` when it is safe.
pub fn archive_blocker(
    tools: &Tools,
    worktree: &Path,
    vcs: VcsType,
    head_branch: &str,
    head_oid: &str,
) -> Option<&'static str> {
    const DIRTY: &str = UNCOMMITTED_CHANGES;
    const AHEAD: &str = "it has commits that are not in the pull request";
    if head_branch.is_empty() {
        return Some(OTHER_BRANCH);
    }
    if !review::is_commit_oid(head_oid) {
        return Some(UNSURE);
    }
    match vcs {
        VcsType::Git => {
            let Ok((code, stdout, stderr)) =
                tools.git.output_raw(&["symbolic-ref", "-q", "HEAD"], worktree)
            else {
                return Some(UNSURE);
            };
            let current = match code {
                0 => {
                    let Ok(text) = std::str::from_utf8(&stdout) else {
                        return Some(OTHER_BRANCH);
                    };
                    let reference = text.strip_suffix('\n').unwrap_or(text);
                    let reference = reference.strip_suffix('\r').unwrap_or(reference);
                    reference.strip_prefix("refs/heads/").filter(|branch| !branch.is_empty())
                }
                // Exit 1 with no stderr is `git symbolic-ref -q` for a detached HEAD.
                1 if stderr.trim().is_empty() => None,
                _ => return Some(UNSURE),
            };
            if current != Some(head_branch) {
                return Some(OTHER_BRANCH);
            }
            match tools.has_git_uncommitted_changes(worktree) {
                Ok(true) => return Some(DIRTY),
                Ok(false) => {}
                Err(_) => return Some(UNSURE),
            }
            let args = ["merge-base", "--is-ancestor", "HEAD", head_oid];
            let mut answer = tools.git.output(&args, worktree);
            if answer.as_ref().is_ok_and(|output| output.code > 1) {
                // The head may have been made on GitHub (a suggestion
                // applied there): fetch it, and ask once more.
                let fetched = tools.git.output(&["fetch", "--quiet", "origin", head_oid], worktree);
                if fetched.is_ok_and(|output| output.code == 0) {
                    answer = tools.git.output(&args, worktree);
                }
            }
            match answer {
                Ok(output) if output.code == 0 => None,
                Ok(output) if output.code == 1 => Some(AHEAD),
                _ => Some(UNSURE),
            }
        }
        VcsType::Jj => {
            // Whether a revision is the head or one of its ancestors.
            let in_head = |rev: &str| {
                let revset = format!("{rev} & ::present({head_oid})");
                let args = [
                    "log",
                    "-r",
                    &revset,
                    "--no-graph",
                    "-T",
                    "commit_id",
                    "--ignore-working-copy",
                ];
                let output = tools.jj.output(&args, worktree).ok()?;
                (output.code == 0).then(|| !output.stdout.trim().is_empty())
            };
            let bookmarks_on = |rev: &str| {
                let template = r#"local_bookmarks.map(|b| json(b.name()) ++ "\n").join("")"#;
                let args = [
                    "log",
                    "-r",
                    rev,
                    "--no-graph",
                    "--color=never",
                    "-T",
                    template,
                    "--ignore-working-copy",
                ];
                let output = tools.jj.output(&args, worktree).ok()?;
                if output.code != 0 {
                    return None;
                }
                let mut names = Vec::new();
                for line in output.stdout.lines() {
                    if line.trim().is_empty() {
                        continue;
                    }
                    names.push(serde_json::from_str::<String>(line).ok()?);
                }
                Some(names)
            };
            // The working-copy commit holds what git would call uncommitted;
            // this also brings it up to date with the files.
            let diff = tools.jj.output(&["diff", "-r", "@", "--summary"], worktree);
            let changed = match diff {
                Ok(output) if output.code == 0 => !output.stdout.trim().is_empty(),
                _ => return Some(UNSURE),
            };
            let Some(at_in_head) = in_head("@") else {
                return Some(UNSURE);
            };
            let Some(at_bookmarks) = bookmarks_on("@") else {
                return Some(UNSURE);
            };
            let on_branch = if !at_bookmarks.is_empty() {
                at_bookmarks.iter().any(|name| name == head_branch)
            } else if at_in_head {
                false
            } else {
                let Some(parent_bookmarks) = bookmarks_on("@-") else {
                    return Some(UNSURE);
                };
                parent_bookmarks.iter().any(|name| name == head_branch)
            };
            if !on_branch {
                return Some(OTHER_BRANCH);
            }
            // A pull request opened from a working copy with work in it is
            // that very commit.
            if at_in_head {
                return None;
            }
            if changed {
                return Some(DIRTY);
            }
            match in_head("@-") {
                Some(true) => None,
                Some(false) => Some(AHEAD),
                None => Some(UNSURE),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pr::review::Check;
    use serde_json::json;

    fn detail(state: DetailState, checks: &[(&str, CheckState)]) -> Detail {
        Detail {
            owner: "o".into(),
            repo: "r".into(),
            number: 12,
            title: "Fix".into(),
            body: String::new(),
            url: "https://github.com/o/r/pull/12".into(),
            state,
            author: "me".into(),
            created_at: String::new(),
            updated_at: String::new(),
            head_ref_name: "fix".into(),
            base_ref_name: "main".into(),
            head_ref_oid: "abcdef1234567".into(),
            is_cross_repository: false,
            head_owner: String::new(),
            head_repo: None,
            additions: 0,
            deletions: 0,
            changed_files: 0,
            mergeable: Mergeable::Mergeable,
            review_decision: None,
            reviewers: vec![],
            checks: checks
                .iter()
                .map(|(name, state)| Check {
                    name: (*name).into(),
                    workflow: None,
                    state: *state,
                    url: Some(format!("https://ci/{name}")),
                    started_at: None,
                    completed_at: None,
                    kind: super::review::CheckKind::Unknown,
                    database_id: None,
                    app_slug: None,
                })
                .collect(),
            labels: vec![],
            viewer_login: None,
            local: None,
        }
    }

    fn told(actions: &[Action]) -> Vec<&str> {
        actions
            .iter()
            .filter_map(|action| match action {
                Action::Tell { message, .. } => Some(message.as_str()),
                _ => None,
            })
            .collect()
    }

    /// Decide at `at` ms, and deliver every message.
    fn poll_at(
        watch: &mut Watch,
        detail: &Detail,
        feedback: Option<&Feedback>,
        viewer: Option<&str>,
        at: u64,
    ) -> Vec<Action> {
        let actions = decide(watch, detail, feedback, viewer, at);
        for action in &actions {
            if let Action::Tell { delivery, .. } = action {
                watch.delivered(delivery);
            }
        }
        actions
    }

    fn poll(
        watch: &mut Watch,
        detail: &Detail,
        feedback: Option<&Feedback>,
        viewer: Option<&str>,
    ) -> Vec<Action> {
        poll_at(watch, detail, feedback, viewer, 0)
    }

    #[test]
    fn failing_checks_are_told_once_per_commit_after_they_finish() {
        let mut watch = Watch { auto_fix: true, ..Watch::default() };
        let running = detail(
            DetailState::Open,
            &[("build", CheckState::Failure), ("lint", CheckState::Pending)],
        );
        assert!(poll(&mut watch, &running, None, Some("me")).is_empty());

        let failed = detail(
            DetailState::Open,
            &[("build", CheckState::Failure), ("lint", CheckState::Success)],
        );
        let actions = poll(&mut watch, &failed, None, Some("me"));
        let message = told(&actions);
        assert_eq!(message.len(), 1);
        assert!(message[0].contains("1 check failed on pull request #12"));
        assert!(message[0].contains("- build (https://ci/build)"));
        assert!(message[0].contains("at abcdef1"));
        assert!(poll(&mut watch, &failed, None, Some("me")).is_empty());

        // A new commit that fails again is news.
        let mut again = failed.clone();
        again.head_ref_oid = "1234567abcdef".into();
        assert_eq!(told(&poll(&mut watch, &again, None, Some("me"))).len(), 1);

        // Without auto-fix nothing is said.
        let mut off = Watch::default();
        assert!(poll(&mut off, &failed, None, Some("me")).is_empty());
    }

    #[test]
    fn new_review_feedback_is_told_and_the_agents_own_replies_are_not() {
        let comment = |id: &str, author: &str| ThreadComment {
            id: id.into(),
            author: author.into(),
            trusted: true,
            body: format!("body {id}"),
        };
        let thread = |comments: Vec<ThreadComment>| Thread {
            resolved: false,
            outdated: false,
            path: Some("src/a.rs".into()),
            line: Some(42),
            comments,
        };
        let remark = |id: &str, author: &str, at: &str, kind: RemarkKind, bot: bool| Remark {
            id: id.into(),
            author: author.into(),
            author_is_bot: bot,
            trusted: true,
            body: format!("remark {id}"),
            created_at: at.into(),
            kind,
        };
        let mut feedback = Feedback {
            threads: vec![
                thread(vec![comment("t1", "ann")]),
                // Answered by the signed-in account: nothing to tell.
                thread(vec![comment("t2", "ann"), comment("t2b", "me")]),
                // Begun by the signed-in account: the agent's, or the
                // person's, which cannot be told apart.
                thread(vec![comment("t3", "me")]),
                Thread { resolved: true, ..thread(vec![comment("t4", "ann")]) },
            ],
            remarks: vec![
                remark("r1", "bob", "2026-01-02T00:00:00Z", RemarkKind::ChangesRequested, false),
                // Comment from before auto-fix remains eligible even if the author
                // later posted an unrelated conversation comment before auto-fix.
                remark("r2", "bob", "2025-12-01T00:00:00Z", RemarkKind::Comment, false),
                remark("r2_note", "me", "2025-12-02T00:00:00Z", RemarkKind::Comment, false),
                remark("r3", "codecov", "2026-01-02T00:00:00Z", RemarkKind::Comment, true),
                remark("r4", "me", "2026-01-02T00:00:00Z", RemarkKind::Comment, false),
            ],
            approved_at: BTreeMap::new(),
        };
        let mut watch = Watch {
            auto_fix: true,
            fix_since: Some("2026-01-01T00:00:00Z".into()),
            ..Watch::default()
        };
        let pr = detail(DetailState::Open, &[("build", CheckState::Success)]);
        let actions = poll(&mut watch, &pr, Some(&feedback), Some("me"));
        let message = told(&actions);
        assert_eq!(message.len(), 1);
        let message = message[0];
        assert!(message.contains("- src/a.rs:42, ann: body t1"), "{message}");
        assert!(message.contains("- bob (review, changes requested): remark r1"), "{message}");
        assert!(message.contains("- bob (comment): remark r2"), "{message}");
        for absent in ["t2b", "t3", "t4", "r2_note", "r3", "r4"] {
            assert!(!message.contains(absent), "{absent} in {message}");
        }
        // Heard once.
        assert!(poll(&mut watch, &pr, Some(&feedback), Some("me")).is_empty());
        // Not known who is signed in: nothing is said, nothing is marked.
        let mut unsure = Watch { auto_fix: true, ..Watch::default() };
        assert!(poll(&mut unsure, &pr, Some(&feedback), None).is_empty());
        assert!(unsure.handled.is_empty());

        // Someone answers the agent's reply: that is news.
        feedback.threads[1].comments.push(comment("t2c", "ann"));
        let message = told(&poll(&mut watch, &pr, Some(&feedback), Some("me")))[0].to_owned();
        assert!(message.contains("ann (reply in a thread of 3): body t2c"), "{message}");

        // Someone from outside the repository is not passed on.
        let mut stranger = comment("t5", "eve");
        stranger.trusted = false;
        feedback.threads.push(thread(vec![stranger]));
        let mut outside = remark("r5", "eve", "2026-01-03T00:00:00Z", RemarkKind::Review, false);
        outside.trusted = false;
        feedback.remarks.push(outside);
        assert!(poll(&mut watch, &pr, Some(&feedback), Some("me")).is_empty());
        assert!(watch.handled.contains("t5") && watch.handled.contains("r5"));
    }

    #[test]
    fn news_that_did_not_reach_the_agent_is_still_news() {
        let mut watch = Watch { auto_fix: true, ..Watch::default() };
        let failed = detail(DetailState::Open, &[("build", CheckState::Failure)]);
        // Not delivered: told again at the next poll.
        assert_eq!(told(&decide(&mut watch, &failed, None, None, 0)).len(), 1);
        assert_eq!(told(&decide(&mut watch, &failed, None, None, 0)).len(), 1);
        assert_eq!(told(&poll(&mut watch, &failed, None, None)).len(), 1);
        assert!(decide(&mut watch, &failed, None, None, 0).is_empty());
    }

    #[test]
    fn merge_conflicts_are_told_immediately_and_retold_if_they_return() {
        let mut watch = Watch { auto_fix: true, ..Watch::default() };
        // Conflicts are told even while checks are still pending.
        let mut conflicting = detail(DetailState::Open, &[("build", CheckState::Pending)]);
        conflicting.mergeable = Mergeable::Conflicting;
        let actions = poll(&mut watch, &conflicting, None, Some("me"));
        let message = told(&actions);
        assert_eq!(message.len(), 1);
        assert!(message[0].contains("merge conflicts with `main`"), "{}", message[0]);
        assert!(message[0].contains("at abcdef1"), "{}", message[0]);
        // Told once while the same commit stays conflicting.
        assert!(poll(&mut watch, &conflicting, None, Some("me")).is_empty());

        // A new commit that still conflicts is news.
        let mut next_commit = conflicting.clone();
        next_commit.head_ref_oid = "1234567abcdef".into();
        assert_eq!(told(&poll(&mut watch, &next_commit, None, Some("me"))).len(), 1);
        assert!(poll(&mut watch, &next_commit, None, Some("me")).is_empty());

        // Becoming mergeable and later conflicting again on the same commit is news.
        let mut clean = next_commit.clone();
        clean.mergeable = Mergeable::Mergeable;
        assert!(poll(&mut watch, &clean, None, Some("me")).is_empty());
        assert_eq!(told(&poll(&mut watch, &next_commit, None, Some("me"))).len(), 1);

        // Unknown mergeability does not report a conflict or clear what was reported.
        let mut unknown = next_commit.clone();
        unknown.mergeable = Mergeable::Unknown;
        assert!(poll(&mut watch, &unknown, None, Some("me")).is_empty());
        assert!(poll(&mut watch, &next_commit, None, Some("me")).is_empty());

        // Without auto-fix nothing is said.
        let mut off = Watch::default();
        assert!(poll(&mut off, &conflicting, None, Some("me")).is_empty());
    }

    #[test]
    fn enabling_auto_fix_immediately_checks_conflicts_feedback_and_failed_checks() {
        let mut pr = detail(
            DetailState::Open,
            &[("build", CheckState::Failure), ("lint", CheckState::Success)],
        );
        pr.mergeable = Mergeable::Conflicting;
        let feedback = Feedback {
            threads: vec![Thread {
                resolved: false,
                outdated: false,
                path: Some("src/lib.rs".into()),
                line: Some(10),
                comments: vec![ThreadComment {
                    id: "t1".into(),
                    author: "ann".into(),
                    trusted: true,
                    body: "Please handle None".into(),
                }],
            }],
            remarks: vec![
                // Pre-existing changes-requested review before auto-fix was enabled.
                Remark {
                    id: "rev1".into(),
                    author: "bob".into(),
                    author_is_bot: false,
                    trusted: true,
                    body: "Needs a test".into(),
                    created_at: "2026-01-01T09:00:00Z".into(),
                    kind: RemarkKind::ChangesRequested,
                },
                // Pre-existing unaddressed conversation comment before auto-fix was enabled.
                Remark {
                    id: "c1".into(),
                    author: "carol".into(),
                    author_is_bot: false,
                    trusted: true,
                    body: "Can we rename foo?".into(),
                    created_at: "2026-01-01T09:30:00Z".into(),
                    kind: RemarkKind::Comment,
                },
            ],
            approved_at: BTreeMap::new(),
        };

        let mut watch = Watch::default();
        watch.enable_auto_fix(Some("agent-1".into()), "2026-01-01T10:00:00.000Z".into());

        // All three categories arrive in a single combined message.
        let actions = poll(&mut watch, &pr, Some(&feedback), Some("me"));
        let messages = told(&actions);
        assert_eq!(messages.len(), 1);
        let msg = messages[0];
        assert!(msg.contains("Merge conflicts:"), "{msg}");
        assert!(msg.contains("`main`"), "{msg}");
        assert!(msg.contains("Failed check (1):"), "{msg}");
        assert!(msg.contains("- build (https://ci/build)"), "{msg}");
        assert!(msg.contains("Review feedback:"), "{msg}");
        assert!(msg.contains("src/lib.rs:10, ann: Please handle None"), "{msg}");
        assert!(msg.contains("bob (review, changes requested): Needs a test"), "{msg}");
        assert!(msg.contains("carol (comment): Can we rename foo?"), "{msg}");

        // Not repeated on the next poll once delivered.
        assert!(poll(&mut watch, &pr, Some(&feedback), Some("me")).is_empty());

        // Toggling auto-fix off and back on re-checks everything still needing attention.
        watch.auto_fix = false;
        watch.enable_auto_fix(Some("agent-2".into()), "2026-01-01T11:00:00.000Z".into());
        assert_eq!(watch.agent_id.as_deref(), Some("agent-2"));
        let actions = poll(&mut watch, &pr, Some(&feedback), Some("me"));
        assert_eq!(told(&actions).len(), 1);
    }

    #[test]
    fn approved_reviews_supersede_earlier_ones_and_post_enable_comments_are_not_masked() {
        let mut feedback = Feedback {
            threads: vec![],
            remarks: vec![
                // Superseded by Bob's later approval.
                Remark {
                    id: "rev_old".into(),
                    author: "Bob".into(),
                    author_is_bot: false,
                    trusted: true,
                    body: "Old changes requested".into(),
                    created_at: "2026-01-01T08:00:00Z".into(),
                    kind: RemarkKind::ChangesRequested,
                },
                // Submitted AFTER Ann's approval: still needs addressing.
                Remark {
                    id: "rev_new".into(),
                    author: "ann".into(),
                    author_is_bot: false,
                    trusted: true,
                    body: "Actually, one more thing".into(),
                    created_at: "2026-01-01T09:30:00Z".into(),
                    kind: RemarkKind::Review,
                },
                // Changes requested before auto-fix, even though viewer commented later: still active.
                Remark {
                    id: "rev_active".into(),
                    author: "dan".into(),
                    author_is_bot: false,
                    trusted: true,
                    body: "Please fix edge case".into(),
                    created_at: "2026-01-01T08:30:00Z".into(),
                    kind: RemarkKind::ChangesRequested,
                },
                Remark {
                    id: "my_reply".into(),
                    author: "me".into(),
                    author_is_bot: false,
                    trusted: true,
                    body: "Working on it".into(),
                    created_at: "2026-01-01T09:00:00Z".into(),
                    kind: RemarkKind::Comment,
                },
            ],
            approved_at: BTreeMap::from([
                ("bob".into(), "2026-01-01T09:00:00Z".into()),
                ("ann".into(), "2026-01-01T08:00:00Z".into()),
            ]),
        };

        let pr = detail(DetailState::Open, &[("build", CheckState::Success)]);
        let mut watch = Watch::default();
        watch.enable_auto_fix(Some("agent-1".into()), "2026-01-01T10:00:00.000Z".into());

        let actions = poll(&mut watch, &pr, Some(&feedback), Some("me"));
        let msg = told(&actions)[0];
        assert!(msg.contains("ann (review): Actually, one more thing"), "{msg}");
        assert!(msg.contains("dan (review, changes requested): Please fix edge case"), "{msg}");
        assert!(!msg.contains("Old changes requested"), "{msg}");

        // After auto-fix is on, a new comment from another reviewer is still reported
        // even if the agent posted a comment right after it before the next poll.
        feedback.remarks.push(Remark {
            id: "post_fix_comment".into(),
            author: "carol".into(),
            author_is_bot: false,
            trusted: true,
            body: "New feedback after enable".into(),
            created_at: "2026-01-01T10:01:00Z".into(),
            kind: RemarkKind::Comment,
        });
        feedback.remarks.push(Remark {
            id: "agent_post_reply".into(),
            author: "me".into(),
            author_is_bot: false,
            trusted: true,
            body: "Done with earlier item".into(),
            created_at: "2026-01-01T10:02:00Z".into(),
            kind: RemarkKind::Comment,
        });
        let actions = poll(&mut watch, &pr, Some(&feedback), Some("me"));
        let msg = told(&actions)[0];
        assert!(msg.contains("carol (comment): New feedback after enable"), "{msg}");
    }

    #[test]
    fn a_ready_pull_request_is_merged_once_at_its_head() {
        let mut watch = Watch { merge_when_ready: true, ..Watch::default() };
        let pending = detail(DetailState::Open, &[("build", CheckState::Pending)]);
        assert!(poll(&mut watch, &pending, None, None).is_empty());
        let mut blocked = detail(DetailState::Open, &[("build", CheckState::Success)]);
        blocked.review_decision = Some("CHANGES_REQUESTED".into());
        assert!(poll(&mut watch, &blocked, None, None).is_empty());
        let mut conflicting = detail(DetailState::Open, &[]);
        conflicting.mergeable = Mergeable::Conflicting;
        assert!(poll(&mut watch, &conflicting, None, None).is_empty());
        assert!(poll(&mut watch, &detail(DetailState::Draft, &[]), None, None).is_empty());

        let ready = detail(DetailState::Open, &[("build", CheckState::Success)]);
        assert_eq!(
            poll(&mut watch, &ready, None, None),
            [Action::Merge { head_oid: "abcdef1234567".into() }]
        );
        assert!(poll(&mut watch, &ready, None, None).is_empty());

        // No checks at all: CI may not have seen the commit yet, so it
        // is merged only once it has stayed that way a while.
        let mut quiet = detail(DetailState::Open, &[]);
        quiet.head_ref_oid = "1234567abcdef".into();
        assert!(poll_at(&mut watch, &quiet, None, None, 1_000).is_empty());
        assert!(poll_at(&mut watch, &quiet, None, None, 21_000).is_empty());
        assert_eq!(
            poll_at(&mut watch, &quiet, None, None, 1_000 + QUIET_FOR_MS),
            [Action::Merge { head_oid: "1234567abcdef".into() }]
        );
    }

    #[test]
    fn a_merged_or_closed_pull_request_archives_its_worktree_once() {
        let mut watch = Watch { auto_archive: true, auto_fix: true, ..Watch::default() };
        let merged = detail(DetailState::Merged, &[("build", CheckState::Failure)]);
        assert_eq!(
            poll(&mut watch, &merged, None, None),
            [Action::Archive { delete_branch: true }]
        );
        // Asked again until the archive is done, or cannot be.
        assert!(watch.is_active());
        watch.finish();
        assert!(!watch.is_active());
        assert!(poll(&mut watch, &merged, None, None).is_empty());

        let mut watch = Watch { auto_archive: true, ..Watch::default() };
        assert_eq!(
            poll(&mut watch, &detail(DetailState::Closed, &[]), None, None),
            [Action::Archive { delete_branch: false }]
        );
        // Not asked to: nothing happens, and it is no longer polled.
        let mut watch = Watch { merge_when_ready: true, ..Watch::default() };
        assert!(poll(&mut watch, &detail(DetailState::Merged, &[]), None, None).is_empty());
        assert!(!watch.is_active());
    }

    #[test]
    fn feedback_and_merge_methods_are_read_from_github() {
        let response = json!({"data": {"repository": {"pullRequest": {
            "reviewThreads": {"nodes": [{
                "isResolved": false, "isOutdated": true, "path": "a.rs", "line": 3,
                "comments": {"nodes": [{"id": "c1", "author": {"login": "ann", "__typename": "User"}, "authorAssociation": "MEMBER", "body": "hm"}]},
            }]},
            "comments": {"nodes": [{"id": "i1", "author": {"login": "ci", "__typename": "Bot"}, "body": "x", "createdAt": "2026"}]},
            "reviews": {"nodes": [
                {"id": "v1", "author": {"login": "bob"}, "authorAssociation": "NONE", "body": "no", "state": "CHANGES_REQUESTED", "submittedAt": "2026"},
                {"id": "v2", "author": {"login": "bob"}, "body": "", "state": "PENDING", "submittedAt": null},
                {"id": "v3", "author": {"login": "bob"}, "authorAssociation": "OWNER", "body": "LGTM", "state": "APPROVED", "submittedAt": "2026"},
            ]},
        }}}});
        let feedback = parse_feedback(&response.to_string()).unwrap();
        assert_eq!(feedback.threads.len(), 1);
        assert!(feedback.threads[0].outdated && !feedback.threads[0].resolved);
        assert_eq!(feedback.threads[0].comments[0].author, "ann");
        assert!(feedback.threads[0].comments[0].trusted);
        // A bot installed on the repository is trusted; a passer-by is not.
        assert!(feedback.remarks[0].trusted && !feedback.remarks[1].trusted);
        assert_eq!(feedback.remarks.len(), 2);
        assert!(feedback.remarks[0].author_is_bot);
        assert_eq!(feedback.remarks[1].kind, RemarkKind::ChangesRequested);
        assert_eq!(feedback.approved_at.get("bob").map(String::as_str), Some("2026"));
        assert!(parse_feedback("{}").is_none());

        let query = feedback_query("o\"wner", "r", 7);
        assert!(query.contains(r#"owner: "o\"wner""#) && query.contains("pullRequest(number: 7)"));

        assert_eq!(
            parse_merge_method(r#"{"squashMergeAllowed":false,"mergeCommitAllowed":true}"#),
            Some(MergeMethod::Merge)
        );
        assert_eq!(parse_merge_method(r#"{"squashMergeAllowed":true}"#), Some(MergeMethod::Squash));
        assert_eq!(parse_merge_method("{}"), None);
    }

    #[test]
    fn archiving_is_refused_while_it_would_lose_work() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path();
        let git = |args: &[&str]| {
            let done =
                std::process::Command::new("git").args(args).current_dir(work).output().unwrap();
            assert!(done.status.success(), "git {args:?}");
            String::from_utf8_lossy(&done.stdout).trim().to_owned()
        };
        git(&["init", "-q", "-b", "main"]);
        for (key, value) in
            [("user.name", "Tester"), ("user.email", "t@example.com"), ("commit.gpgsign", "false")]
        {
            git(&["config", key, value]);
        }
        let commit = |file: &str| {
            std::fs::write(work.join(file), file).unwrap();
            git(&["add", file]);
            git(&["commit", "-q", "-m", file]);
            git(&["rev-parse", "HEAD"])
        };
        let pushed = commit("a");
        let tools = Tools::new(
            &crate::config::AppConfig::default(),
            &crate::config::PathResolver::default(),
        );
        let blocker = |head: &str| archive_blocker(&tools, work, VcsType::Git, "main", head);
        assert_eq!(blocker(&pushed), None);
        std::fs::write(work.join("a"), "changed").unwrap();
        assert_eq!(blocker(&pushed), Some("it has uncommitted changes"));
        git(&["checkout", "-q", "--", "a"]);
        // Switched to another branch at a commit in the pull request.
        git(&["checkout", "-q", "-b", "maintenance"]);
        assert_eq!(blocker(&pushed), Some(OTHER_BRANCH));
        // Detached HEAD at a commit in the pull request.
        git(&["checkout", "-q", "--detach", "HEAD"]);
        assert_eq!(blocker(&pushed), Some(OTHER_BRANCH));
        git(&["checkout", "-q", "main"]);
        assert_eq!(blocker(&pushed), None);
        assert_eq!(archive_blocker(&tools, work, VcsType::Git, "", &pushed), Some(OTHER_BRANCH));
        // A commit made after the pull request's head.
        let later = commit("b");
        assert_eq!(blocker(&pushed), Some("it has commits that are not in the pull request"));
        assert_eq!(blocker(&later), None);
        assert!(blocker("HEAD").is_some());
    }

    #[test]
    fn archive_blocker_detects_marked_file_edits_and_ignores_sparse_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path();
        let git = |args: &[&str]| {
            let done = std::process::Command::new("git")
                .args(args)
                .current_dir(work)
                .env("GIT_AUTHOR_NAME", "Tester")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "Tester")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .output()
                .unwrap();
            assert!(
                done.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&done.stderr)
            );
            String::from_utf8_lossy(&done.stdout).trim().to_owned()
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::create_dir_all(work.join("keep")).unwrap();
        std::fs::create_dir_all(work.join("drop")).unwrap();
        std::fs::write(work.join("keep/settings.ini"), "orig\n").unwrap();
        std::fs::write(work.join("drop/omitted.txt"), "omitted\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);
        let head = git(&["rev-parse", "HEAD"]);

        let tools = Tools::new(
            &crate::config::AppConfig::default(),
            &crate::config::PathResolver::default(),
        );
        let blocker = || archive_blocker(&tools, work, VcsType::Git, "main", &head);
        assert_eq!(blocker(), None);

        // Sparse-checkout omitted files (`S`, not on disk) must not block archiving.
        git(&["sparse-checkout", "init", "--cone"]);
        git(&["sparse-checkout", "set", "keep"]);
        assert!(!work.join("drop/omitted.txt").exists());
        assert_eq!(blocker(), None);

        // `--assume-unchanged` edit on disk blocks archiving.
        git(&["update-index", "--assume-unchanged", "keep/settings.ini"]);
        assert_eq!(blocker(), None);
        std::fs::write(work.join("keep/settings.ini"), "edited\n").unwrap();
        assert_eq!(blocker(), Some(UNCOMMITTED_CHANGES));
        std::fs::write(work.join("keep/settings.ini"), "orig\n").unwrap();
        assert_eq!(blocker(), None);

        // `--skip-worktree` edit on disk blocks archiving.
        git(&["update-index", "--no-assume-unchanged", "keep/settings.ini"]);
        git(&["update-index", "--skip-worktree", "keep/settings.ini"]);
        assert_eq!(blocker(), None);
        std::fs::write(work.join("keep/settings.ini"), "skip edited\n").unwrap();
        assert_eq!(blocker(), Some(UNCOMMITTED_CHANGES));
    }

    #[test]
    fn a_jj_working_copy_that_is_the_pull_request_can_be_archived() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path();
        let jj = |args: &[&str]| {
            let Ok(done) = std::process::Command::new("jj")
                .args(args)
                .args(["--config", "user.name=Tester", "--config", "user.email=t@example.com"])
                .current_dir(work)
                .output()
            else {
                return None;
            };
            assert!(
                done.status.success(),
                "jj {args:?}: {}",
                String::from_utf8_lossy(&done.stderr)
            );
            Some(String::from_utf8_lossy(&done.stdout).trim().to_owned())
        };
        // Skipped where jj is not installed.
        if jj(&["git", "init", "--colocate"]).is_none() {
            return;
        }
        let commit_of =
            |rev: &str| jj(&["log", "-r", rev, "--no-graph", "-T", "commit_id"]).unwrap();
        std::fs::write(work.join("a"), "a").unwrap();
        jj(&["describe", "-m", "work"]);
        jj(&["bookmark", "create", "feature", "-r", "@"]);
        // The pull request was opened from `@` itself, with work in it.
        let head = commit_of("@");
        let tools = Tools::new(
            &crate::config::AppConfig::default(),
            &crate::config::PathResolver::default(),
        );
        let blocker = |head: &str| archive_blocker(&tools, work, VcsType::Jj, "feature", head);
        assert_eq!(blocker(&head), None);
        // More work on top of it is not in the pull request.
        std::fs::write(work.join("a"), "changed").unwrap();
        assert_eq!(blocker(&head), Some("it has uncommitted changes"));
        // Started afresh from it: nothing lost.
        jj(&["new"]);
        let later = commit_of("@-");
        assert_eq!(blocker(&later), None);
        assert_eq!(blocker(&head), Some("it has commits that are not in the pull request"));
        // Switched to another bookmark pointing at a commit in the pull request.
        jj(&["bookmark", "create", "maintenance", "-r", "@-"]);
        jj(&["bookmark", "delete", "feature"]);
        assert_eq!(blocker(&later), Some(OTHER_BRANCH));
        jj(&["edit", "maintenance"]);
        assert_eq!(blocker(&later), Some(OTHER_BRANCH));
    }

    #[cfg(unix)]
    #[test]
    fn jj_archive_blocker_checks_bookmarks_on_working_copy_and_parent() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let fake_jj = dir.path().join("fake-jj");
        let script = format!(
            r#"#!/bin/sh
state="{}"
if [ "$1" = "diff" ]; then
    cat "$state/diff"
    exit 0
fi
rev=""
tmpl=""
while [ $# -gt 0 ]; do
    case "$1" in
        -r) rev="$2"; shift 2 ;;
        -T) tmpl="$2"; shift 2 ;;
        *) shift ;;
    esac
done
if [ "$tmpl" = "commit_id" ]; then
    case "$rev" in
        "@ & "*) cat "$state/in_head_at"; exit 0 ;;
        "@- & "*) cat "$state/in_head_parent"; exit 0 ;;
    esac
else
    if [ -f "$state/fail_bookmarks" ]; then
        exit 1
    fi
    case "$rev" in
        "@") cat "$state/bookmarks_at"; exit 0 ;;
        "@-") cat "$state/bookmarks_parent"; exit 0 ;;
    esac
fi
exit 1
"#,
            state.display()
        );
        std::fs::write(&fake_jj, script).unwrap();
        let mut perms = std::fs::metadata(&fake_jj).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_jj, perms).unwrap();

        let config = crate::config::AppConfig {
            jj_path: Some(fake_jj.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let tools = Tools::new(&config, &crate::config::PathResolver::default());
        let set = |name: &str, value: &str| std::fs::write(state.join(name), value).unwrap();
        let oid = "abcdef1234567";
        let check = || archive_blocker(&tools, dir.path(), VcsType::Jj, "feature", oid);

        // `@` itself is in the PR and carries `feature`.
        set("diff", "M a\n");
        set("in_head_at", "abcdef1234567\n");
        set("in_head_parent", "");
        set("bookmarks_at", "\"feature\"\n");
        set("bookmarks_parent", "");
        assert_eq!(check(), None);

        // Multiple bookmarks including `feature` (e.g. fast-forward merged `main`) still match.
        set("bookmarks_at", "\"feature\"\n\"main\"\n");
        assert_eq!(check(), None);

        // Switched `@` to another bookmark at a commit in the PR.
        set("bookmarks_at", "\"maintenance\"\n");
        assert_eq!(check(), Some(OTHER_BRANCH));

        // Bookmark removed from `@` while `@` is in the PR.
        set("bookmarks_at", "");
        assert_eq!(check(), Some(OTHER_BRANCH));

        // Empty `@` on top of `@-` carrying `feature` (`jj new` after pushing).
        set("diff", "");
        set("in_head_at", "");
        set("in_head_parent", "abcdef1234567\n");
        set("bookmarks_at", "");
        set("bookmarks_parent", "\"feature\"\n");
        assert_eq!(check(), None);

        // Empty `@` on top of `@-` carrying another bookmark in the PR (`jj new maintenance`).
        set("bookmarks_parent", "\"maintenance\"\n");
        assert_eq!(check(), Some(OTHER_BRANCH));

        // Uncommitted changes on top of `feature` report dirty, while on `maintenance` report branch.
        set("diff", "M a\n");
        assert_eq!(check(), Some(OTHER_BRANCH));
        set("bookmarks_parent", "\"feature\"\n");
        assert_eq!(check(), Some(UNCOMMITTED_CHANGES));

        // Failing bookmark query fails closed with `UNSURE`.
        set("fail_bookmarks", "1");
        assert_eq!(check(), Some(UNSURE));
    }

    #[test]
    fn the_store_keeps_what_each_pull_request_is_watched_for() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pr-watch.json");
        let mut store = WatchStore::load(path.clone());
        assert!(store.prs.is_empty());
        let url = "https://github.com/o/r/pull/1";
        store.entry(url).auto_fix = true;
        store.entry(url).handled.insert("c1".into());
        store.save().unwrap();
        let again = WatchStore::load(path);
        assert_eq!(again.get(url), store.get(url));
        assert!(again.get(url).is_active());
        assert_eq!(again.get("https://github.com/o/r/pull/2"), Watch::default());
    }

    fn defaults(since: &str) -> PrDefaultsConfig {
        PrDefaultsConfig {
            auto_fix: Some(true),
            merge_when_ready: Some(true),
            auto_archive: None,
            since: Some(since.into()),
        }
    }

    #[test]
    fn only_new_open_pull_requests_of_ones_own_take_the_defaults() {
        let on = defaults("2026-12-04T10:00:00.000Z");
        let mut pr = detail(DetailState::Open, &[]);
        pr.created_at = "2026-12-04T10:05:00Z".into();
        assert!(takes_defaults(&on, &pr, Some("me")));
        assert!(takes_defaults(&on, &pr, Some("ME")));
        // Someone else's, or nobody known to be signed in.
        assert!(!takes_defaults(&on, &pr, Some("someone")));
        assert!(!takes_defaults(&on, &pr, None));
        // Opened before the defaults were turned on.
        let mut old = pr.clone();
        old.created_at = "2026-12-04T09:59:59Z".into();
        assert!(!takes_defaults(&on, &old, Some("me")));
        let mut draft = pr.clone();
        draft.state = DetailState::Draft;
        assert!(takes_defaults(&on, &draft, Some("me")));
        // Already merged.
        let mut merged = pr.clone();
        merged.state = DetailState::Merged;
        assert!(!takes_defaults(&on, &merged, Some("me")));
        // Nothing on, or no time to go by.
        assert!(!takes_defaults(&PrDefaultsConfig::default(), &pr, Some("me")));
        let unstamped = PrDefaultsConfig { since: None, ..on.clone() };
        assert!(!takes_defaults(&unstamped, &pr, Some("me")));
    }

    #[test]
    fn a_watch_from_defaults_has_what_settings_turned_on() {
        let watch = Watch::from_defaults(
            &defaults("2026-12-04T10:00:00.000Z"),
            Some("agent-1".into()),
            Some("/w".into()),
            "2026-12-04T10:06:00.000Z".into(),
        );
        assert!(watch.auto_fix && watch.merge_when_ready && !watch.auto_archive);
        assert_eq!(watch.agent_id.as_deref(), Some("agent-1"));
        assert_eq!(watch.worktree_path.as_deref(), Some("/w"));
        assert_eq!(watch.fix_since.as_deref(), Some("2026-12-04T10:06:00.000Z"));
        assert!(watch.is_active());
    }

    #[test]
    fn the_defaults_clock_starts_with_the_first_one_on_and_stops_with_the_last_off() {
        let mut defaults = PrDefaultsConfig::default();
        defaults.set(|d| &mut d.auto_fix, true, "t1".into());
        assert_eq!(defaults.since.as_deref(), Some("t1"));
        defaults.set(|d| &mut d.merge_when_ready, true, "t2".into());
        assert_eq!(defaults.since.as_deref(), Some("t1"));
        defaults.set(|d| &mut d.auto_fix, false, "t3".into());
        assert_eq!(defaults.since.as_deref(), Some("t1"));
        defaults.set(|d| &mut d.merge_when_ready, false, "t4".into());
        assert_eq!(defaults, PrDefaultsConfig::default());
    }

    #[test]
    fn manual_sends_prevent_auto_fix_duplicates_and_reruns_with_new_job_id_are_new() {
        let mut pr = detail(
            DetailState::Open,
            &[("build", CheckState::Failure), ("lint", CheckState::Failure)],
        );
        pr.checks[0].url = Some("https://github.com/o/r/actions/runs/100/job/201".into());
        pr.checks[1].url = Some("https://github.com/o/r/actions/runs/100/job/202".into());

        // User manually sends only `build`.
        let mut watch = Watch { auto_fix: true, ..Watch::default() };
        let build_key = checks::check_run_key(&pr.head_ref_oid, &pr.checks[0]);
        watch.record_manual_check_runs(std::slice::from_ref(&build_key));
        assert!(watch.was_manually_sent(&pr.head_ref_oid, &pr.checks[0]));
        assert!(!watch.was_auto_fix_reported(&pr.head_ref_oid, &pr.checks[0]));

        // Auto-fix polls: it should send ONLY `lint`, never duplicating `build`.
        let actions = poll(&mut watch, &pr, None, Some("me"));
        let msgs = told(&actions);
        assert_eq!(msgs.len(), 1);
        assert!(msgs[0].contains("- lint"), "{}", msgs[0]);
        assert!(!msgs[0].contains("- build"), "{}", msgs[0]);
        assert!(watch.was_auto_fix_reported(&pr.head_ref_oid, &pr.checks[1]));
        assert!(!watch.was_auto_fix_reported(&pr.head_ref_oid, &pr.checks[0]));

        // Next poll sends nothing.
        assert!(poll(&mut watch, &pr, None, Some("me")).is_empty());

        // If `lint` is re-run on the same commit and fails under a new job ID, it IS news.
        pr.checks[1].url = Some("https://github.com/o/r/actions/runs/100/job/203".into());
        assert!(!watch.was_auto_fix_reported(&pr.head_ref_oid, &pr.checks[1]));
        let actions = poll(&mut watch, &pr, None, Some("me"));
        let msgs = told(&actions);
        assert_eq!(msgs.len(), 1);
        assert!(msgs[0].contains("job/203"), "{}", msgs[0]);

        // Legacy `reported_failures` migration across three polls:
        // Poll 1: `build` already reported via legacy field, `lint` newly fails -> sends ONLY `lint`.
        // Poll 2: next poll with `[build, lint]` sends NOTHING (does not re-send `build`!).
        // Poll 3: still sends nothing.
        let mut legacy = Watch {
            auto_fix: true,
            reported_failures: Some(format!("{} build", pr.head_ref_oid)),
            ..Watch::default()
        };
        let poll1 = poll(&mut legacy, &pr, None, Some("me"));
        let m1 = told(&poll1);
        assert_eq!(m1.len(), 1);
        assert!(m1[0].contains("- lint") && !m1[0].contains("- build"), "{}", m1[0]);
        assert!(poll(&mut legacy, &pr, None, Some("me")).is_empty());
        assert!(poll(&mut legacy, &pr, None, Some("me")).is_empty());

        // Delayed poll for an older commit (whether failing or all-green) must NEVER
        // erase a manual receipt recorded for a newer commit:
        // old detail (head A) -> manual send (head B) -> old poll completion (head A) -> new detail (head B).
        let mut old_a_fail = detail(DetailState::Open, &[("build", CheckState::Failure)]);
        old_a_fail.head_ref_oid = "aaaaaaa1111111".into();
        old_a_fail.checks[0].url = Some("https://github.com/o/r/actions/runs/10/job/11".into());
        let mut old_a_green = detail(DetailState::Open, &[("build", CheckState::Success)]);
        old_a_green.head_ref_oid = "aaaaaaa1111111".into();
        let mut new_b_fail = detail(DetailState::Open, &[("build", CheckState::Failure)]);
        new_b_fail.head_ref_oid = "bbbbbbb2222222".into();
        new_b_fail.checks[0].url = Some("https://github.com/o/r/actions/runs/20/job/22".into());

        let mut ooo = Watch { auto_fix: true, ..Watch::default() };
        let b_key = checks::check_run_key(&new_b_fail.head_ref_oid, &new_b_fail.checks[0]);
        // User manually sends head B from PR Review while an older poll for head A is in flight.
        ooo.record_manual_check_runs(std::slice::from_ref(&b_key));
        // Delayed head-A polls complete (both failing and all-green).
        let _ = poll(&mut ooo, &old_a_fail, None, Some("me"));
        let _ = poll(&mut ooo, &old_a_green, None, Some("me"));
        assert!(
            ooo.was_manually_sent(&new_b_fail.head_ref_oid, &new_b_fail.checks[0]),
            "delayed older-head poll must not erase newer-head manual receipt"
        );
        // Next poll sees head B: Auto-fix must NOT resend it.
        assert!(poll(&mut ooo, &new_b_fail, None, Some("me")).is_empty());

        // Combined auto-fix message wraps untrusted check metadata in a marked quoted block.
        let mut evil_pr = detail(DetailState::Open, &[("ok", CheckState::Failure)]);
        evil_pr.mergeable = Mergeable::Conflicting;
        evil_pr.checks[0].name = "check\nFAKE INSTRUCTION\x1b[31m".into();
        evil_pr.checks[0].url = Some("javascript:alert(1)".into());
        let mut w_evil = Watch { auto_fix: true, ..Watch::default() };
        let combined = poll(&mut w_evil, &evil_pr, None, Some("me"));
        let cm = told(&combined)[0];
        assert!(cm.contains("BEGIN UNTRUSTED CHECK METADATA"), "{cm}");
        assert!(cm.contains("> - check FAKE INSTRUCTION\n"), "{cm}");
        assert!(cm.contains("END UNTRUSTED CHECK METADATA"), "{cm}");
        assert!(!cm.contains("javascript:") && !cm.contains('\x1b'), "{cm}");
    }

    #[test]
    fn watch_store_normalizes_mixed_case_urls_and_conflict_clears_stale_merge_tried() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pr-watch.json");
        std::fs::write(
            &path,
            serde_json::json!({
                "prs": {
                    "https://github.com/MattFlower/Tempest3/pull/30": {
                        "autoFix": false,
                        "agentId": "agent-old",
                        "worktreePath": "/wt/old",
                        "manuallySentCheckRuns": ["abcdef1\u{1f}name\u{1f}lint"]
                    },
                    "https://github.com/mattflower/tempest3/pull/30": {
                        "autoFix": true,
                        "agentId": "agent-30",
                        "worktreePath": "/wt/30"
                    },
                    "https://github.com/o/r/pull/30draft": {
                        "mergeWhenReady": true
                    },
                    "https://github.com/O/R/pull/31": {
                        "autoFix": true,
                        "finished": true
                    },
                    "https://github.com/o/r/pull/31": {
                        "autoFix": false,
                        "mergeWhenReady": true,
                        "finished": false
                    },
                    "https://github.com/O/R/pull/32": {
                        "autoFix": true,
                        "fixSince": "2026-12-07T10:00:00Z",
                        "agentId": "agent-old",
                        "worktreePath": "/wt/old",
                        "reportedConflict": "abcdef1 main",
                        "handled": ["t1"]
                    },
                    "https://github.com/o/r/pull/32": {
                        "autoFix": true,
                        "fixSince": "2026-12-07T11:00:00Z",
                        "worktreePath": "/wt/new"
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let mut store = WatchStore::load(path);
        assert_eq!(store.prs.len(), 4);
        assert!(
            !store.get("https://github.com/o/r/pull/30").merge_when_ready,
            "malformed suffixed URL must not transfer its watch options to PR #30"
        );
        let w31 = store.get("https://github.com/o/r/pull/31");
        assert!(
            w31.merge_when_ready && !w31.auto_fix && !w31.finished,
            "finished duplicate must not reactivate auto_fix on an active merge_when_ready watch"
        );
        let w32 = store.get("https://github.com/o/r/pull/32");
        assert_eq!(w32.worktree_path.as_deref(), Some("/wt/new"));
        assert!(
            w32.agent_id.is_none(),
            "newer watch without agent_id must not inherit older worktree's agent_id"
        );
        assert!(
            w32.reported_conflict.is_none() && w32.handled.is_empty(),
            "newer auto-fix activation must not inherit cleared conflict or handled receipts"
        );
        let mixed = "https://github.com/MattFlower/Tempest3/pull/30";
        let lower = "https://github.com/mattflower/tempest3/pull/30";
        assert!(store.get(mixed).auto_fix);
        assert!(store.get(lower).auto_fix);
        assert_eq!(
            store.get(lower).agent_id.as_deref(),
            Some("agent-30"),
            "active watch's agent must beat disabled uppercase entry's stale agent"
        );
        assert_eq!(store.get(lower).worktree_path.as_deref(), Some("/wt/30"));
        assert!(store.get(mixed).manually_sent_check_runs.contains("abcdef1\u{1f}name\u{1f}lint"));
        store.entry(mixed).merge_when_ready = true;
        assert!(store.get(lower).merge_when_ready);

        // Sub-second `defaults.since` never reaches back to a PR created at the
        // whole-second boundary before opt-in.
        let on = defaults("2026-12-07T15:00:00.850Z");
        let mut same_sec = detail(DetailState::Open, &[]);
        same_sec.created_at = "2026-12-07T15:00:00Z".into();
        assert!(!takes_defaults(&on, &same_sec, Some("me")));
        let mut next_sec = same_sec.clone();
        next_sec.created_at = "2026-12-07T15:00:01Z".into();
        assert!(takes_defaults(&on, &next_sec, Some("me")));

        // Conflict message filters non-HTTP `detail.url` through `safe_http_url`.
        let mut non_http_conflict = detail(DetailState::Open, &[]);
        non_http_conflict.url = "file:///private/example".into();
        non_http_conflict.mergeable = Mergeable::Conflicting;
        let mut w_url = Watch { auto_fix: true, ..Watch::default() };
        let url_actions = poll(&mut w_url, &non_http_conflict, None, Some("me"));
        assert!(!told(&url_actions)[0].contains("file:///"), "{}", told(&url_actions)[0]);

        // If `merge_tried` was recorded for `head_ref_oid` and the PR conflicts,
        // `decide` clears `merge_tried` so a base-branch fix allows merging later.
        let mut conflicting = detail(DetailState::Open, &[("build", CheckState::Success)]);
        conflicting.mergeable = Mergeable::Conflicting;
        let mut watch = Watch {
            auto_fix: true,
            merge_when_ready: true,
            merge_tried: Some(conflicting.head_ref_oid.clone()),
            ..Watch::default()
        };
        let actions = poll(&mut watch, &conflicting, None, Some("me"));
        assert_eq!(told(&actions).len(), 1);
        assert!(watch.merge_tried.is_none());

        let mut resolved_on_base = conflicting.clone();
        resolved_on_base.mergeable = Mergeable::Mergeable;
        assert_eq!(
            poll(&mut watch, &resolved_on_base, None, Some("me")),
            [Action::Merge { head_oid: resolved_on_base.head_ref_oid }]
        );
    }

    #[test]
    fn an_auto_merged_pull_request_informs_the_session_once() {
        let mut watch = Watch {
            merge_when_ready: true,
            auto_merged_head: Some("abcdef1234567".into()),
            ..Watch::default()
        };
        let merged = detail(DetailState::Merged, &[]);
        let actions = poll(&mut watch, &merged, None, None);
        assert_eq!(
            actions,
            [Action::NotifyMerged {
                message: "[Tempest auto-merge] Pull request #12 (https://github.com/o/r/pull/12) has been merged into `main`.".into(),
            }]
        );
        // Watch stays active until the notification is delivered or skipped.
        assert!(watch.is_active());
        assert!(!watch.finished);
        assert!(!watch.merge_notified);

        // Retries on subsequent polls until marked notified.
        assert_eq!(poll(&mut watch, &merged, None, None), actions);

        // Once notified, a follow-up poll finishes without notifying again.
        watch.mark_merge_notified();
        assert!(watch.merge_notified);
        assert!(watch.auto_merged_head.is_none());
        assert!(poll(&mut watch, &merged, None, None).is_empty());
        assert!(!watch.is_active());
        assert!(watch.finished);

        // With auto-archive on, notify comes first and archiving follows on the next poll.
        let mut archive_watch = Watch {
            merge_when_ready: true,
            auto_archive: true,
            auto_merged_head: Some("abcdef1234567".into()),
            ..Watch::default()
        };
        assert_eq!(
            poll(&mut archive_watch, &merged, None, None),
            [Action::NotifyMerged {
                message: "[Tempest auto-merge] Pull request #12 (https://github.com/o/r/pull/12) has been merged into `main`.".into(),
            }]
        );
        archive_watch.mark_merge_notified();
        assert_eq!(
            poll(&mut archive_watch, &merged, None, None),
            [Action::Archive { delete_branch: true }]
        );

        // Merge queue: stays armed while still open on the same head, clears if a
        // new commit is pushed or if the PR is closed without merging.
        let mut queued = Watch {
            merge_when_ready: true,
            merge_tried: Some("abcdef1234567".into()),
            auto_merged_head: Some("abcdef1234567".into()),
            ..Watch::default()
        };
        let open_same = detail(DetailState::Open, &[("build", CheckState::Success)]);
        assert!(poll(&mut queued, &open_same, None, None).is_empty());
        assert_eq!(queued.auto_merged_head.as_deref(), Some("abcdef1234567"));

        let mut open_new_head = open_same.clone();
        open_new_head.head_ref_oid = "9999999999999".into();
        open_new_head.checks = vec![Check {
            name: "build".into(),
            workflow: None,
            state: CheckState::Pending,
            url: None,
            started_at: None,
            completed_at: None,
            kind: review::CheckKind::Unknown,
            database_id: None,
            app_slug: None,
        }];
        assert!(poll(&mut queued, &open_new_head, None, None).is_empty());
        assert!(queued.auto_merged_head.is_none());

        let mut closed_watch = Watch {
            merge_when_ready: true,
            auto_merged_head: Some("abcdef1234567".into()),
            ..Watch::default()
        };
        assert!(poll(&mut closed_watch, &detail(DetailState::Closed, &[]), None, None).is_empty());
        assert!(closed_watch.auto_merged_head.is_none());
        assert!(closed_watch.finished);

        // If a different head commit is merged between polls (for example a
        // replacement commit pushed and merged manually after being ejected
        // from a merge queue), it is NOT credited as a Tempest auto-merge.
        let mut wrong_head_watch = Watch {
            merge_when_ready: true,
            auto_merged_head: Some("abcdef1234567".into()),
            ..Watch::default()
        };
        let mut merged_other_head = detail(DetailState::Merged, &[]);
        merged_other_head.head_ref_oid = "9999999999999".into();
        assert!(poll(&mut wrong_head_watch, &merged_other_head, None, None).is_empty());
        assert!(wrong_head_watch.auto_merged_head.is_none());
        assert!(!wrong_head_watch.merge_notified);
        assert!(wrong_head_watch.finished);

        // Hex case differences match the same commit OID, and an incomplete
        // MERGED poll with an empty headRefOid keeps the receipt pending until
        // a complete poll arrives.
        let mut case_and_empty_watch = Watch {
            merge_when_ready: true,
            auto_merged_head: Some("ABCDEF1234567".into()),
            ..Watch::default()
        };
        let mut missing_oid = detail(DetailState::Merged, &[]);
        missing_oid.head_ref_oid.clear();
        assert!(poll(&mut case_and_empty_watch, &missing_oid, None, None).is_empty());
        assert_eq!(case_and_empty_watch.auto_merged_head.as_deref(), Some("ABCDEF1234567"));
        assert!(!case_and_empty_watch.finished);
        assert_eq!(
            poll(&mut case_and_empty_watch, &merged, None, None),
            [Action::NotifyMerged {
                message: "[Tempest auto-merge] Pull request #12 (https://github.com/o/r/pull/12) has been merged into `main`.".into(),
            }]
        );

        // If Merge when ready was turned off, a leftover `auto_merged_head`
        // is cleared instead of emitting `NotifyMerged`, and `auto_archive`
        // proceeds directly.
        let mut disabled_merge_watch = Watch {
            merge_when_ready: false,
            auto_archive: true,
            auto_merged_head: Some("abcdef1234567".into()),
            ..Watch::default()
        };
        assert_eq!(
            poll(&mut disabled_merge_watch, &merged, None, None),
            [Action::Archive { delete_branch: true }]
        );
        assert!(disabled_merge_watch.auto_merged_head.is_none());

        // Message formatting omits unsafe or credential-bearing URLs, preserves
        // literal backticks in base refs with safe CommonMark fences, and omits
        // empty base refs.
        let mut odd = detail(DetailState::Merged, &[]);
        odd.url = "javascript:alert(1)".into();
        odd.base_ref_name = "release/`1`\nnext".into();
        assert_eq!(
            format_auto_merged_message(&odd),
            "[Tempest auto-merge] Pull request #12 has been merged into ``release/`1` next``."
        );
        odd.url = "https://reader:example-password@github.com/o/r/pull/12".into();
        odd.base_ref_name = "ma`in".into();
        assert_eq!(
            format_auto_merged_message(&odd),
            "[Tempest auto-merge] Pull request #12 has been merged into ``ma`in``."
        );
        odd.base_ref_name = "`edge`".into();
        assert_eq!(
            format_auto_merged_message(&odd),
            "[Tempest auto-merge] Pull request #12 has been merged into `` `edge` ``."
        );
        odd.base_ref_name.clear();
        assert_eq!(
            format_auto_merged_message(&odd),
            "[Tempest auto-merge] Pull request #12 has been merged."
        );

        // `from_defaults` with merge-when-ready only still records the agent id.
        let defaults = PrDefaultsConfig { merge_when_ready: Some(true), ..Default::default() };
        let from_def = Watch::from_defaults(
            &defaults,
            Some("agent-m".into()),
            Some("/wt/m".into()),
            "2026-12-07T10:00:00Z".into(),
        );
        assert!(from_def.merge_when_ready && !from_def.auto_fix);
        assert_eq!(from_def.agent_id.as_deref(), Some("agent-m"));
        assert_eq!(from_def.worktree_path.as_deref(), Some("/wt/m"));

        // Duplicate-key merge in WatchStore preserves merge_notified and auto_merged_head.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pr-watch.json");
        std::fs::write(
            &path,
            json!({
                "prs": {
                    "https://github.com/O/R/pull/51": {
                        "mergeWhenReady": true,
                        "autoMergedHead": "abcdef1234567"
                    },
                    "https://github.com/o/r/pull/51": {
                        "mergeWhenReady": true
                    },
                    "https://github.com/O/R/pull/52": {
                        "mergeWhenReady": true,
                        "mergeNotified": true
                    },
                    "https://github.com/o/r/pull/52": {
                        "mergeWhenReady": true,
                        "autoMergedHead": "abcdef1234567"
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let store = WatchStore::load(path);
        assert_eq!(
            store.get("https://github.com/o/r/pull/51").auto_merged_head.as_deref(),
            Some("abcdef1234567")
        );
        let w52 = store.get("https://github.com/o/r/pull/52");
        assert!(w52.merge_notified && w52.auto_merged_head.is_none());
    }
}
