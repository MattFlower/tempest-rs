//! Watching a pull request on someone's behalf: telling the agent that
//! opened it about failing checks and new review feedback (auto-fix),
//! merging it once it is ready, and archiving its workspace once it is
//! merged or closed.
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
use super::review::{self, CheckState, Detail, DetailState, MergeMethod, Mergeable};
use crate::config::{Paths, read_json, to_pretty_json, write_atomic};

/// How much of a comment goes into a message to the agent.
const BODY_LIMIT: usize = 1200;

/// What one pull request is watched for, and what has been done about it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Watch {
    /// Tell the agent about failing checks and new review feedback.
    pub auto_fix: bool,
    /// Merge once the checks pass and GitHub says it can be merged.
    pub merge_when_ready: bool,
    /// Archive the workspace once the pull request is merged or closed.
    pub auto_archive: bool,
    /// Left out of the Session panel's list.
    pub dismissed: bool,
    /// The agent (its terminal id) auto-fix tells.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// The workspace the pull request was opened from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
    /// When auto-fix was turned on (ISO 8601). Plain comments from before
    /// then are not sent; open review threads are, whenever they began.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix_since: Option<String>,
    /// Comments and reviews already sent, or passed over, by id.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub handled: BTreeSet<String>,
    /// The failures last reported: the head commit and the failing checks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reported_failures: Option<String>,
    /// The head commit a merge was last tried at.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge_tried: Option<String>,
    /// Merged or closed, and dealt with.
    pub finished: bool,
}

impl Watch {
    /// Whether anything needs GitHub to be asked about this one.
    pub fn is_active(&self) -> bool {
        !self.finished && (self.auto_fix || self.merge_when_ready || self.auto_archive)
    }
}

/// Every watched pull request, by address.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WatchStore {
    path: PathBuf,
    pub prs: BTreeMap<String, Watch>,
}

impl WatchStore {
    pub fn file(paths: &Paths) -> PathBuf {
        paths.root().join("pr-watch.json")
    }

    /// The store at `path`; empty when the file is missing or unreadable.
    pub fn load(path: PathBuf) -> WatchStore {
        let prs = read_json(&path)
            .and_then(|value| serde_json::from_value(value["prs"].clone()).ok())
            .unwrap_or_default();
        WatchStore { path, prs }
    }

    pub fn save(&self) -> std::io::Result<()> {
        write_atomic(&self.path, &to_pretty_json(&serde_json::json!({ "prs": self.prs })))
    }

    pub fn get(&self, url: &str) -> Watch {
        self.prs.get(url).cloned().unwrap_or_default()
    }

    pub fn entry(&mut self, url: &str) -> &mut Watch {
        self.prs.entry(url.to_owned()).or_default()
    }
}

/// One comment in a review thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadComment {
    pub id: String,
    pub author: String,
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
}

/// The GraphQL query for a pull request's threads, comments and reviews.
fn feedback_query(owner: &str, repo: &str, number: u64) -> String {
    let author = "author { login __typename }";
    format!(
        "query {{ repository(owner: {}, name: {}) {{ pullRequest(number: {number}) {{ \
         reviewThreads(first: 100) {{ nodes {{ isResolved isOutdated path line \
         comments(first: 50) {{ nodes {{ id {author} body }} }} }} }} \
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
                    body: text(&comment["body"]),
                })
                .collect(),
        })
        .collect();
    let remark = |node: &Value, kind: RemarkKind, at: &str| Remark {
        id: text(&node["id"]),
        author: text(&node["author"]["login"]),
        author_is_bot: node["author"]["__typename"].as_str() == Some("Bot"),
        body: text(&node["body"]),
        created_at: text(&node[at]),
        kind,
    };
    let mut remarks: Vec<Remark> = nodes(&pr["comments"])
        .iter()
        .map(|node| remark(node, RemarkKind::Comment, "createdAt"))
        .collect();
    for node in nodes(&pr["reviews"]) {
        let kind = match node["state"].as_str() {
            Some("CHANGES_REQUESTED") => RemarkKind::ChangesRequested,
            Some("PENDING") => continue,
            _ => RemarkKind::Review,
        };
        remarks.push(remark(&node, kind, "submittedAt"));
    }
    Some(Feedback { threads, remarks })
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
    /// Type this into the agent's terminal.
    Tell(String),
    /// Merge, if the head is still this commit.
    Merge { head_oid: String },
    /// Archive the workspace; delete its branch only after a merge.
    Archive { delete_branch: bool },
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

/// Decide what to do about a pull request now, given what GitHub says
/// about it and who `gh` is signed in as. Records what it decides in
/// `watch`, so that the same news is not acted on twice.
pub fn decide(
    watch: &mut Watch,
    detail: &Detail,
    feedback: Option<&Feedback>,
    viewer: Option<&str>,
) -> Vec<Action> {
    let mut actions = Vec::new();
    if watch.finished {
        return actions;
    }
    if matches!(detail.state, DetailState::Merged | DetailState::Closed) {
        if watch.auto_archive {
            actions.push(Action::Archive { delete_branch: detail.state == DetailState::Merged });
            watch.finished = true;
        }
        return actions;
    }
    let pending = detail.checks.iter().any(|check| check.state == CheckState::Pending);
    let failing: Vec<_> =
        detail.checks.iter().filter(|check| check.state == CheckState::Failure).collect();
    let slug = format!("{}/{}", detail.owner, detail.repo);
    let number = detail.number;

    if watch.auto_fix {
        // Failures are told once the checks have all finished, so that
        // one message covers the commit.
        if !failing.is_empty() && !pending {
            let mut names: Vec<&str> = failing.iter().map(|check| check.name.as_str()).collect();
            names.sort_unstable();
            let key = format!("{} {}", detail.head_ref_oid, names.join(","));
            if watch.reported_failures.as_deref() != Some(key.as_str()) {
                let mut message = format!(
                    "[Tempest auto-fix] {} check{} failed on pull request #{number} ({}) at {}:\n",
                    failing.len(),
                    if failing.len() == 1 { "" } else { "s" },
                    detail.url,
                    short(&detail.head_ref_oid),
                );
                for check in &failing {
                    match &check.url {
                        Some(url) => message.push_str(&format!("- {} ({url})\n", check.name)),
                        None => message.push_str(&format!("- {}\n", check.name)),
                    }
                }
                message.push_str(&format!(
                    "Find out why (`gh pr checks {number} --repo {slug}`, `gh run view <run-id> --repo {slug} --log-failed`), fix it, and push."
                ));
                actions.push(Action::Tell(message));
                watch.reported_failures = Some(key);
            }
        }
        if let Some(feedback) = feedback {
            let items = new_feedback(watch, feedback, viewer);
            if !items.is_empty() {
                let mut message = format!(
                    "[Tempest auto-fix] New review feedback on pull request #{number} ({}):\n",
                    detail.url
                );
                for item in items {
                    message.push_str(&format!("\n- {item}"));
                }
                message.push_str(
                    "\n\nMake the changes that should be made and push. Reply on a thread (`gh api`) where a change is not the answer.",
                );
                actions.push(Action::Tell(message));
            }
        }
    }

    if watch.merge_when_ready
        && detail.state == DetailState::Open
        && !pending
        && failing.is_empty()
        && detail.mergeable == Mergeable::Mergeable
        && !matches!(
            detail.review_decision.as_deref(),
            Some("CHANGES_REQUESTED" | "REVIEW_REQUIRED")
        )
        && review::is_commit_oid(&detail.head_ref_oid)
        && watch.merge_tried.as_deref() != Some(detail.head_ref_oid.as_str())
    {
        watch.merge_tried = Some(detail.head_ref_oid.clone());
        actions.push(Action::Merge { head_oid: detail.head_ref_oid.clone() });
    }
    actions
}

/// The feedback not yet handled, each as a line for the agent, marking
/// it handled.
fn new_feedback(watch: &mut Watch, feedback: &Feedback, viewer: Option<&str>) -> Vec<String> {
    let mine = |author: &str| viewer.is_some_and(|viewer| viewer.eq_ignore_ascii_case(author));
    let mut items = Vec::new();
    for thread in &feedback.threads {
        let Some(last) = thread.comments.last() else {
            continue;
        };
        if thread.resolved || thread.outdated || watch.handled.contains(&last.id) {
            continue;
        }
        // A reply from the signed-in account is the agent's own answer
        // (or the person's), and needs no telling. A thread that account
        // began, as a note to the agent, does.
        if thread.comments.len() > 1 && mine(&last.author) {
            watch.handled.insert(last.id.clone());
            continue;
        }
        watch.handled.insert(last.id.clone());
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
        let before =
            watch.fix_since.as_deref().is_some_and(|since| remark.created_at.as_str() < since);
        // Plain comments from bots are mostly reports (coverage, previews);
        // reviews from them are reviews.
        let skip = remark.body.trim().is_empty()
            || mine(&remark.author)
            || before
            || (remark.author_is_bot && remark.kind == RemarkKind::Comment);
        watch.handled.insert(remark.id.clone());
        if skip {
            continue;
        }
        let what = match remark.kind {
            RemarkKind::Comment => "comment",
            RemarkKind::Review => "review",
            RemarkKind::ChangesRequested => "review, changes requested",
        };
        items.push(format!("{} ({what}): {}", remark.author, clip(&remark.body)));
    }
    items
}

/// Everything a poll needs from GitHub about one pull request.
pub fn fetch(
    tools: &Tools,
    owner: &str,
    repo: &str,
    number: u64,
    with_feedback: bool,
) -> Result<(Detail, Option<Feedback>), String> {
    let detail = review::fetch_detail(tools, &[], owner, repo, number)?;
    let feedback =
        if with_feedback && matches!(detail.state, DetailState::Open | DetailState::Draft) {
            // The checks are still worth acting on without the comments.
            fetch_feedback(tools, owner, repo, number).ok()
        } else {
            None
        };
    Ok((detail, feedback))
}

/// Whether a workspace has work that archiving it would lose.
pub fn has_uncommitted_work(tools: &Tools, workspace: &Path) -> bool {
    tools
        .git
        .output(&["status", "--porcelain"], workspace)
        .map_or(true, |output| output.code != 0 || !output.stdout.trim().is_empty())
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
                Action::Tell(text) => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn failing_checks_are_told_once_per_commit_after_they_finish() {
        let mut watch = Watch { auto_fix: true, ..Watch::default() };
        let running = detail(
            DetailState::Open,
            &[("build", CheckState::Failure), ("lint", CheckState::Pending)],
        );
        assert!(decide(&mut watch, &running, None, Some("me")).is_empty());

        let failed = detail(
            DetailState::Open,
            &[("build", CheckState::Failure), ("lint", CheckState::Success)],
        );
        let actions = decide(&mut watch, &failed, None, Some("me"));
        let message = told(&actions);
        assert_eq!(message.len(), 1);
        assert!(message[0].contains("1 check failed on pull request #12"));
        assert!(message[0].contains("- build (https://ci/build)"));
        assert!(message[0].contains("at abcdef1"));
        assert!(decide(&mut watch, &failed, None, Some("me")).is_empty());

        // A new commit that fails again is news.
        let mut again = failed.clone();
        again.head_ref_oid = "1234567abcdef".into();
        assert_eq!(told(&decide(&mut watch, &again, None, Some("me"))).len(), 1);

        // Without auto-fix nothing is said.
        let mut off = Watch::default();
        assert!(decide(&mut off, &failed, None, Some("me")).is_empty());
    }

    #[test]
    fn new_review_feedback_is_told_and_the_agents_own_replies_are_not() {
        let comment = |id: &str, author: &str| ThreadComment {
            id: id.into(),
            author: author.into(),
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
            body: format!("remark {id}"),
            created_at: at.into(),
            kind,
        };
        let mut feedback = Feedback {
            threads: vec![
                thread(vec![comment("t1", "ann")]),
                // Answered by the signed-in account: nothing to tell.
                thread(vec![comment("t2", "ann"), comment("t2b", "me")]),
                // A note the person left for the agent.
                thread(vec![comment("t3", "me")]),
                Thread { resolved: true, ..thread(vec![comment("t4", "ann")]) },
            ],
            remarks: vec![
                remark("r1", "bob", "2026-01-02T00:00:00Z", RemarkKind::ChangesRequested, false),
                remark("r2", "bob", "2025-12-01T00:00:00Z", RemarkKind::Comment, false),
                remark("r3", "codecov", "2026-01-02T00:00:00Z", RemarkKind::Comment, true),
                remark("r4", "me", "2026-01-02T00:00:00Z", RemarkKind::Comment, false),
            ],
        };
        let mut watch = Watch {
            auto_fix: true,
            fix_since: Some("2026-01-01T00:00:00Z".into()),
            ..Watch::default()
        };
        let pr = detail(DetailState::Open, &[("build", CheckState::Success)]);
        let actions = decide(&mut watch, &pr, Some(&feedback), Some("me"));
        let message = told(&actions);
        assert_eq!(message.len(), 1);
        let message = message[0];
        assert!(message.contains("- src/a.rs:42, ann: body t1"), "{message}");
        assert!(message.contains("- src/a.rs:42, me: body t3"), "{message}");
        assert!(message.contains("- bob (review, changes requested): remark r1"), "{message}");
        for absent in ["t2b", "t4", "r2", "r3", "r4"] {
            assert!(!message.contains(absent), "{absent} in {message}");
        }
        // Heard once.
        assert!(decide(&mut watch, &pr, Some(&feedback), Some("me")).is_empty());

        // Someone answers the agent's reply: that is news.
        feedback.threads[1].comments.push(comment("t2c", "ann"));
        let message = told(&decide(&mut watch, &pr, Some(&feedback), Some("me")))[0].to_owned();
        assert!(message.contains("ann (reply in a thread of 3): body t2c"), "{message}");
    }

    #[test]
    fn a_ready_pull_request_is_merged_once_at_its_head() {
        let mut watch = Watch { merge_when_ready: true, ..Watch::default() };
        let pending = detail(DetailState::Open, &[("build", CheckState::Pending)]);
        assert!(decide(&mut watch, &pending, None, None).is_empty());
        let mut blocked = detail(DetailState::Open, &[("build", CheckState::Success)]);
        blocked.review_decision = Some("CHANGES_REQUESTED".into());
        assert!(decide(&mut watch, &blocked, None, None).is_empty());
        let mut conflicting = detail(DetailState::Open, &[]);
        conflicting.mergeable = Mergeable::Conflicting;
        assert!(decide(&mut watch, &conflicting, None, None).is_empty());
        assert!(decide(&mut watch, &detail(DetailState::Draft, &[]), None, None).is_empty());

        let ready = detail(DetailState::Open, &[("build", CheckState::Success)]);
        assert_eq!(
            decide(&mut watch, &ready, None, None),
            [Action::Merge { head_oid: "abcdef1234567".into() }]
        );
        assert!(decide(&mut watch, &ready, None, None).is_empty());
    }

    #[test]
    fn a_merged_or_closed_pull_request_archives_its_workspace_once() {
        let mut watch = Watch { auto_archive: true, auto_fix: true, ..Watch::default() };
        let merged = detail(DetailState::Merged, &[("build", CheckState::Failure)]);
        assert_eq!(
            decide(&mut watch, &merged, None, None),
            [Action::Archive { delete_branch: true }]
        );
        assert!(watch.finished && !watch.is_active());
        assert!(decide(&mut watch, &merged, None, None).is_empty());

        let mut watch = Watch { auto_archive: true, ..Watch::default() };
        assert_eq!(
            decide(&mut watch, &detail(DetailState::Closed, &[]), None, None),
            [Action::Archive { delete_branch: false }]
        );
        // Not asked to: nothing happens.
        let mut watch = Watch::default();
        assert!(decide(&mut watch, &detail(DetailState::Merged, &[]), None, None).is_empty());
    }

    #[test]
    fn feedback_and_merge_methods_are_read_from_github() {
        let response = json!({"data": {"repository": {"pullRequest": {
            "reviewThreads": {"nodes": [{
                "isResolved": false, "isOutdated": true, "path": "a.rs", "line": 3,
                "comments": {"nodes": [{"id": "c1", "author": {"login": "ann", "__typename": "User"}, "body": "hm"}]},
            }]},
            "comments": {"nodes": [{"id": "i1", "author": {"login": "ci", "__typename": "Bot"}, "body": "x", "createdAt": "2026"}]},
            "reviews": {"nodes": [
                {"id": "v1", "author": {"login": "bob"}, "body": "no", "state": "CHANGES_REQUESTED", "submittedAt": "2026"},
                {"id": "v2", "author": {"login": "bob"}, "body": "", "state": "PENDING", "submittedAt": null},
            ]},
        }}}});
        let feedback = parse_feedback(&response.to_string()).unwrap();
        assert_eq!(feedback.threads.len(), 1);
        assert!(feedback.threads[0].outdated && !feedback.threads[0].resolved);
        assert_eq!(feedback.threads[0].comments[0].author, "ann");
        assert_eq!(feedback.remarks.len(), 2);
        assert!(feedback.remarks[0].author_is_bot);
        assert_eq!(feedback.remarks[1].kind, RemarkKind::ChangesRequested);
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
}
