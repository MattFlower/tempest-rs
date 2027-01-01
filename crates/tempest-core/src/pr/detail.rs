//! What GitHub says about a branch's pull request: its state, reviews,
//! checks and review threads.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::{Tools, parse_github_remote, run};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrState {
    Open,
    Draft,
    Merged,
    Closed,
}

/// Where a pull request's reviewers stand, each counted by their latest review.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReviewSummary {
    pub approved: u32,
    pub changes_requested: u32,
}

/// A pull request's review threads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CommentCounts {
    /// Open threads nobody has answered.
    pub no_response: u32,
    /// Open threads with a reply.
    pub unresolved: u32,
    pub resolved: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrDetail {
    pub number: u64,
    pub url: String,
    pub state: PrState,
    pub title: String,
    pub head_ref_name: String,
    /// Who has the repository its branch is in. Empty when that is gone.
    pub head_owner: String,
    /// The repository its branch is in (`owner/repo`, lower case), when GitHub gives it.
    pub head_repo: Option<String>,
    pub is_cross_repository: bool,
    /// ISO 8601.
    pub opened_at: String,
    pub merged_at: Option<String>,
    pub reviews: ReviewSummary,
    pub comments: CommentCounts,
    pub checks_passed: u32,
    pub checks_failed: u32,
}

/// Read `gh pr view --json number,url,state,title,createdAt,mergedAt,isDraft,reviews,statusCheckRollup`.
pub fn transform(raw: &Value, comments: CommentCounts) -> PrDetail {
    let text = |key: &str| raw[key].as_str().unwrap_or_default().to_owned();
    let state = match raw["state"].as_str() {
        Some("MERGED") => PrState::Merged,
        Some("CLOSED") => PrState::Closed,
        _ if raw["isDraft"].as_bool() == Some(true) => PrState::Draft,
        _ => PrState::Open,
    };
    // A reviewer's later verdict replaces their earlier one; comments are
    // not verdicts.
    let mut latest: BTreeMap<&str, &str> = BTreeMap::new();
    for review in raw["reviews"].as_array().into_iter().flatten() {
        if let Some(verdict @ ("APPROVED" | "CHANGES_REQUESTED" | "DISMISSED")) =
            review["state"].as_str()
        {
            latest.insert(review["author"]["login"].as_str().unwrap_or("unknown"), verdict);
        }
    }
    let count = |verdict: &str| latest.values().filter(|state| **state == verdict).count() as u32;
    let (mut checks_passed, mut checks_failed) = (0, 0);
    for check in raw["statusCheckRollup"].as_array().into_iter().flatten() {
        // A check run has a conclusion (or, while running, a status); an
        // older commit status has only a state.
        let outcome = ["conclusion", "state", "status"]
            .iter()
            .find_map(|key| check[*key].as_str().filter(|value| !value.is_empty()));
        match outcome {
            Some("SUCCESS" | "NEUTRAL" | "SKIPPED") => checks_passed += 1,
            Some("FAILURE" | "ERROR" | "TIMED_OUT" | "CANCELLED") => checks_failed += 1,
            _ => {}
        }
    }
    let (head_owner, head_repo) = super::parse_head_repo(raw);
    PrDetail {
        number: raw["number"].as_u64().unwrap_or(0),
        url: text("url"),
        state,
        title: text("title"),
        head_ref_name: text("headRefName"),
        head_owner,
        head_repo,
        is_cross_repository: raw["isCrossRepository"].as_bool().unwrap_or(false),
        opened_at: text("createdAt"),
        merged_at: raw["mergedAt"].as_str().filter(|at| !at.is_empty()).map(str::to_owned),
        reviews: ReviewSummary {
            approved: count("APPROVED"),
            changes_requested: count("CHANGES_REQUESTED"),
        },
        comments,
        checks_passed,
        checks_failed,
    }
}

/// The GraphQL query for a pull request's review threads.
fn threads_query(owner: &str, repo: &str, number: u64) -> String {
    format!(
        "query {{ repository(owner: {}, name: {}) {{ pullRequest(number: {number}) {{ \
         reviewThreads(first: 100) {{ nodes {{ isResolved comments(first: 1) {{ totalCount }} }} }} }} }} }}",
        Value::String(owner.to_owned()),
        Value::String(repo.to_owned()),
    )
}

/// Count the threads in the answer to [`threads_query`].
pub fn parse_comment_counts(response: &str) -> CommentCounts {
    let mut counts = CommentCounts::default();
    let Ok(data) = serde_json::from_str::<Value>(response) else {
        return counts;
    };
    let threads = &data["data"]["repository"]["pullRequest"]["reviewThreads"]["nodes"];
    for thread in threads.as_array().into_iter().flatten() {
        if thread["isResolved"].as_bool() == Some(true) {
            counts.resolved += 1;
        } else if thread["comments"]["totalCount"].as_u64().unwrap_or(0) <= 1 {
            counts.no_response += 1;
        } else {
            counts.unresolved += 1;
        }
    }
    counts
}

/// Ask GitHub about the pull request a branch has. `None` when there is
/// none, the repository is not on GitHub, or `gh` cannot answer.
pub fn fetch(tools: &Tools, repo_path: &Path, branch: &str) -> Option<PrDetail> {
    let remote = run(&tools.git, &["remote", "get-url", "origin"], repo_path).ok()?;
    let owner_repo = parse_github_remote(&remote)?;
    fetch_in(tools, &owner_repo, branch, repo_path)
}

/// What GitHub says about the pull request of `branch` in `owner_repo`,
/// asked with `gh` run in `cwd` (which need not be a checkout: the
/// repository is named). For a folder on another machine, whose remote
/// was read there.
pub fn fetch_in(tools: &Tools, owner_repo: &str, branch: &str, cwd: &Path) -> Option<PrDetail> {
    let repo_path = cwd;
    let (owner, repo) = owner_repo.split_once('/')?;
    let fields = "number,url,state,title,headRefName,headRepository,headRepositoryOwner,isCrossRepository,createdAt,mergedAt,isDraft,reviews,statusCheckRollup";
    let arguments = super::view_by_branch(branch, owner_repo, fields);
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let viewed = run(&tools.gh, &arguments, repo_path).ok()?;
    let raw: Value = serde_json::from_str(&viewed).ok()?;
    let query = format!("query={}", threads_query(owner, repo, raw["number"].as_u64()?));
    // Without the threads the rest is still worth showing.
    let comments = run(&tools.gh, &["api", "graphql", "-f", &query], repo_path)
        .map(|response| parse_comment_counts(&response))
        .unwrap_or_default();
    Some(transform(&raw, comments))
}

/// How long an answer is good for.
const FRESH: Duration = Duration::from_secs(60);

/// Answers from GitHub, kept for a minute so that views which ask often
/// do not each run `gh`.
#[derive(Default)]
pub struct Cache {
    entries: HashMap<(String, String), (Instant, Option<PrDetail>)>,
}

impl Cache {
    /// What was last heard about a branch's pull request, however old.
    /// The outer `None` means nothing has been heard.
    pub fn peek(&self, repo_path: &str, branch: &str) -> Option<&Option<PrDetail>> {
        self.entries.get(&(repo_path.to_owned(), branch.to_owned())).map(|(_, detail)| detail)
    }

    /// Whether it is time to ask again.
    pub fn is_stale(&self, repo_path: &str, branch: &str) -> bool {
        self.entries
            .get(&(repo_path.to_owned(), branch.to_owned()))
            .is_none_or(|(at, _)| at.elapsed() >= FRESH)
    }

    pub fn put(&mut self, repo_path: &str, branch: &str, detail: Option<PrDetail>) {
        self.entries.insert((repo_path.to_owned(), branch.to_owned()), (Instant::now(), detail));
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

/// A branch's pull request, as the Worktree Manager lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchPr {
    pub number: u64,
    pub url: String,
    pub title: String,
    pub state: PrState,
}

/// How many of a repository's latest pull requests are asked for at once.
const BRANCH_PR_LIMIT: &str = "500";
/// How many open pull requests are asked for in one page during background discovery.
const OPEN_BRANCH_PR_LIMIT: usize = 500;
const OPEN_BRANCH_PR_LIMIT_STR: &str = "500";

/// The pull request of each branch, from one `gh pr list` over the
/// repository's latest pull requests rather than one call per branch.
/// A branch with several keeps the one still open, else the newest.
/// Pull requests from forks are left out: their branch names say nothing
/// about this repository's branches.
pub fn branch_prs(tools: &Tools, repo_path: &Path) -> Result<HashMap<String, BranchPr>, String> {
    let owner_repo = super::origin_slug_result(tools, repo_path)?;
    let (listed, _) =
        list_branch_prs_raw(tools, &owner_repo, "all", BRANCH_PR_LIMIT, None, repo_path)?;
    Ok(parse_branch_prs(&listed))
}

/// Result of querying open pull requests for a repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenBranchPrs {
    /// Same-repository open (including draft) pull requests keyed by `headRefName`,
    /// newest first.
    pub prs: HashMap<String, Vec<BranchPr>>,
    /// All open (including draft and cross-repository fork) pull requests
    /// returned in the page, keyed by pull request number.
    pub by_number: HashMap<u64, BranchPr>,
    /// Resolved `owner/repo` slug used for the query (for per-head fallback if truncated).
    pub owner_repo: String,
    /// `true` when GitHub returned a full page of [`OPEN_BRANCH_PR_LIMIT`] PRs
    /// (before filtering cross-repository fork PRs), meaning older open PRs may
    /// exist outside the page and checked-out branches should use
    /// [`open_branch_prs_for_head`].
    pub truncated: bool,
}

/// The open (including draft) pull requests of each branch in `repo_path`,
/// from one `gh pr list --state open` call. Supports Git as well as colocated
/// and non-colocated Jujutsu repositories without escaping to an enclosing Git
/// checkout.
pub fn open_branch_prs(tools: &Tools, repo_path: &Path) -> Result<OpenBranchPrs, String> {
    let owner_repo = super::origin_slug_result(tools, repo_path)?;
    open_branch_prs_in(tools, &owner_repo, repo_path)
}

/// Open (including draft) pull requests per branch for `owner_repo`, running
/// `gh` in `cwd` (which need not be a local checkout).
pub fn open_branch_prs_in(
    tools: &Tools,
    owner_repo: &str,
    cwd: &Path,
) -> Result<OpenBranchPrs, String> {
    open_branch_prs_in_with_limit(tools, owner_repo, cwd, OPEN_BRANCH_PR_LIMIT)
}

fn open_branch_prs_in_with_limit(
    tools: &Tools,
    owner_repo: &str,
    cwd: &Path,
    limit: usize,
) -> Result<OpenBranchPrs, String> {
    let limit_str = if limit == OPEN_BRANCH_PR_LIMIT {
        OPEN_BRANCH_PR_LIMIT_STR.to_owned()
    } else {
        limit.to_string()
    };
    let (listed, raw_count) =
        list_branch_prs_raw(tools, owner_repo, "open", &limit_str, None, cwd)?;
    Ok(OpenBranchPrs {
        prs: parse_open_branch_prs(&listed),
        by_number: parse_open_branch_prs_by_number(&listed),
        owner_repo: owner_repo.to_owned(),
        truncated: raw_count >= limit,
    })
}

/// Targeted lookup for a single pull request by number (for PR checkout
/// worktrees on non-origin remotes or when [`open_branch_prs`] hit its page
/// limit). Returns `Ok(Some(pr))` if open/draft, `Ok(None)` if merged/closed.
pub fn open_branch_pr_by_number(
    tools: &Tools,
    owner_repo: &str,
    number: u64,
    cwd: &Path,
) -> Result<Option<BranchPr>, String> {
    if number == 0 {
        return Ok(None);
    }
    if !super::is_valid_repo_slug(owner_repo) {
        return Err("Invalid repository slug.".to_owned());
    }
    let number_str = number.to_string();
    let args = [
        "pr",
        "view",
        number_str.as_str(),
        "--repo",
        owner_repo,
        "--json",
        "number,url,title,state,isDraft",
    ];
    let viewed = run(&tools.gh, &args, cwd).map_err(|error| error.0)?;
    let raw: Value = serde_json::from_str(&viewed)
        .map_err(|_| "Could not parse PR metadata from GitHub CLI output.".to_owned())?;
    let Some(state_str) = raw["state"].as_str().filter(|s| !s.is_empty()) else {
        return Err("Missing PR state in GitHub CLI output.".to_owned());
    };
    if !state_str.eq_ignore_ascii_case("OPEN") {
        return Ok(None);
    }
    let detail = transform(&raw, CommentCounts::default());
    if !matches!(detail.state, PrState::Open | PrState::Draft) {
        return Ok(None);
    }
    let resolved_number = if detail.number > 0 { detail.number } else { number };
    let url = if detail.url.is_empty() {
        format!("https://github.com/{owner_repo}/pull/{resolved_number}")
    } else {
        detail.url
    };
    Ok(Some(BranchPr { number: resolved_number, url, title: detail.title, state: detail.state }))
}

/// Targeted fallback lookup for a single branch `head` when [`open_branch_prs`]
/// hit its page limit, filtering by `--head` server-side so fork PRs or large
/// open PR backlogs cannot hide a same-repository branch's open PRs.
pub fn open_branch_prs_for_head(
    tools: &Tools,
    owner_repo: &str,
    head: &str,
    cwd: &Path,
) -> Result<Vec<BranchPr>, String> {
    let (listed, _) =
        list_branch_prs_raw(tools, owner_repo, "open", OPEN_BRANCH_PR_LIMIT_STR, Some(head), cwd)?;
    Ok(parse_open_branch_prs(&listed).remove(head).unwrap_or_default())
}

fn list_branch_prs_raw(
    tools: &Tools,
    owner_repo: &str,
    state: &str,
    limit: &str,
    head: Option<&str>,
    cwd: &Path,
) -> Result<(String, usize), String> {
    let mut args = vec![
        "pr",
        "list",
        "--repo",
        owner_repo,
        "--state",
        state,
        "--limit",
        limit,
        "--json",
        "number,url,title,state,isDraft,headRefName,isCrossRepository",
    ];
    if let Some(head) = head {
        args.push("--head");
        args.push(head);
    }
    let listed = run(&tools.gh, &args, cwd).map_err(|error| error.0)?;
    let raw_count = serde_json::from_str::<Value>(&listed)
        .ok()
        .and_then(|v| v.as_array().map(Vec::len))
        .unwrap_or(0);
    Ok((listed, raw_count))
}

/// Read the answer to the `gh pr list --state open` of [`open_branch_prs`],
/// keeping every open (or draft) pull request — including cross-repository
/// fork pull requests — keyed by pull request number.
pub fn parse_open_branch_prs_by_number(listed: &str) -> HashMap<u64, BranchPr> {
    let mut prs: HashMap<u64, BranchPr> = HashMap::new();
    let Ok(Value::Array(listed)) = serde_json::from_str::<Value>(listed) else {
        return prs;
    };
    for raw in &listed {
        if !raw["state"].as_str().is_some_and(|state| state.eq_ignore_ascii_case("OPEN")) {
            continue;
        }
        let detail = transform(raw, CommentCounts::default());
        if detail.number == 0 || !matches!(detail.state, PrState::Open | PrState::Draft) {
            continue;
        }
        prs.entry(detail.number).or_insert(BranchPr {
            number: detail.number,
            url: detail.url,
            title: detail.title,
            state: detail.state,
        });
    }
    prs
}

/// Read the answer to the `gh pr list --state open` of [`open_branch_prs`],
/// keeping every same-repository open (or draft) pull request per branch,
/// newest first.
pub fn parse_open_branch_prs(listed: &str) -> HashMap<String, Vec<BranchPr>> {
    let mut prs: HashMap<String, Vec<BranchPr>> = HashMap::new();
    let Ok(Value::Array(listed)) = serde_json::from_str::<Value>(listed) else {
        return prs;
    };
    for raw in &listed {
        if raw["isCrossRepository"].as_bool() == Some(true) {
            continue;
        }
        let Some(branch) = raw["headRefName"].as_str().filter(|branch| !branch.is_empty()) else {
            continue;
        };
        if !raw["state"].as_str().is_some_and(|state| state.eq_ignore_ascii_case("OPEN")) {
            continue;
        }
        let detail = transform(raw, CommentCounts::default());
        if !matches!(detail.state, PrState::Open | PrState::Draft) {
            continue;
        }
        let pr = BranchPr {
            number: detail.number,
            url: detail.url,
            title: detail.title,
            state: detail.state,
        };
        let entry = prs.entry(branch.to_owned()).or_default();
        if !entry.iter().any(|existing| existing.number == pr.number) {
            entry.push(pr);
        }
    }
    prs
}

/// Read the answer to the `gh pr list` of [`branch_prs`], newest first.
pub fn parse_branch_prs(listed: &str) -> HashMap<String, BranchPr> {
    let mut prs: HashMap<String, BranchPr> = HashMap::new();
    let Ok(Value::Array(listed)) = serde_json::from_str::<Value>(listed) else {
        return prs;
    };
    for raw in &listed {
        if raw["isCrossRepository"].as_bool() == Some(true) {
            continue;
        }
        let Some(branch) = raw["headRefName"].as_str().filter(|branch| !branch.is_empty()) else {
            continue;
        };
        let detail = transform(raw, CommentCounts::default());
        let pr = BranchPr {
            number: detail.number,
            url: detail.url,
            title: detail.title,
            state: detail.state,
        };
        let live = |state: PrState| matches!(state, PrState::Open | PrState::Draft);
        match prs.get(branch) {
            // The newest came first; only an open one displaces it.
            Some(kept) if live(kept.state) || !live(pr.state) => {}
            _ => {
                prs.insert(branch.to_owned(), pr);
            }
        }
    }
    prs
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn each_branch_keeps_its_open_pull_request_else_its_newest() {
        let listed = json!([
            {"number": 9, "url": "u9", "title": "Retry", "state": "CLOSED", "isDraft": false,
             "headRefName": "feature", "isCrossRepository": false},
            {"number": 8, "url": "u8", "title": "Fork", "state": "OPEN", "isDraft": false,
             "headRefName": "main", "isCrossRepository": true},
            {"number": 7, "url": "u7", "title": "Feature", "state": "OPEN", "isDraft": true,
             "headRefName": "feature", "isCrossRepository": false},
            {"number": 6, "url": "u6", "title": "Old", "state": "OPEN", "isDraft": false,
             "headRefName": "feature", "isCrossRepository": false},
            {"number": 5, "url": "u5", "title": "Done", "state": "MERGED", "isDraft": false,
             "headRefName": "done", "isCrossRepository": false},
            {"number": 4, "url": "u4", "title": "Before", "state": "CLOSED", "isDraft": false,
             "headRefName": "done", "isCrossRepository": false},
        ])
        .to_string();
        let prs = parse_branch_prs(&listed);
        assert_eq!(prs.len(), 2, "{prs:?}");
        let feature = &prs["feature"];
        assert_eq!((feature.number, feature.state), (7, PrState::Draft));
        assert_eq!(feature.title, "Feature");
        assert_eq!((prs["done"].number, prs["done"].state), (5, PrState::Merged));
        assert!(!prs.contains_key("main"), "a fork's branch is not this repository's");
    }

    #[test]
    fn an_unreadable_answer_has_no_pull_requests() {
        assert!(parse_branch_prs("not json").is_empty());
        assert!(parse_branch_prs("{}").is_empty());
    }

    #[test]
    fn a_pull_requests_state_reviews_and_checks_are_read() {
        let raw = json!({
            "number": 42,
            "url": "https://github.com/o/r/pull/42",
            "state": "OPEN",
            "isDraft": false,
            "title": "Fix the login",
            "createdAt": "2026-01-01T00:00:00Z",
            "mergedAt": null,
            "reviews": [
                {"author": {"login": "ann"}, "state": "CHANGES_REQUESTED"},
                {"author": {"login": "bob"}, "state": "APPROVED"},
                {"author": {"login": "ann"}, "state": "COMMENTED"},
                {"author": {"login": "ann"}, "state": "APPROVED"},
                {"author": {"login": "cy"}, "state": "CHANGES_REQUESTED"},
                {"author": {"login": "dee"}, "state": "APPROVED"},
                {"author": {"login": "dee"}, "state": "DISMISSED"},
                {"state": "APPROVED"},
            ],
            "statusCheckRollup": [
                {"conclusion": "SUCCESS"},
                {"conclusion": "SKIPPED"},
                {"conclusion": "FAILURE"},
                {"conclusion": "", "status": "IN_PROGRESS"},
                {"status": "ERROR"},
                {"conclusion": "NEUTRAL"},
            ],
        });
        let comments = CommentCounts { no_response: 1, unresolved: 2, resolved: 3 };
        let detail = transform(&raw, comments);
        assert_eq!(
            (detail.number, detail.state, detail.title.as_str()),
            (42, PrState::Open, "Fix the login")
        );
        assert_eq!((detail.opened_at.as_str(), &detail.merged_at), ("2026-01-01T00:00:00Z", &None));
        // ann's last verdict, bob, and the nameless one approve; cy does not; dee's was dismissed.
        assert_eq!(detail.reviews, ReviewSummary { approved: 3, changes_requested: 1 });
        assert_eq!((detail.checks_passed, detail.checks_failed), (3, 2));
        assert_eq!(detail.comments, comments);

        let state = |raw: Value| transform(&raw, CommentCounts::default()).state;
        assert_eq!(state(json!({"state": "OPEN", "isDraft": true})), PrState::Draft);
        assert_eq!(state(json!({"state": "MERGED", "isDraft": true})), PrState::Merged);
        assert_eq!(state(json!({"state": "CLOSED"})), PrState::Closed);
        let merged =
            transform(&json!({"state": "MERGED", "mergedAt": "2026-01-02T00:00:00Z"}), comments);
        assert_eq!(merged.merged_at.as_deref(), Some("2026-01-02T00:00:00Z"));
    }

    #[test]
    fn transform_reads_head_repository_and_falls_back_to_owner() {
        let with_full = transform(
            &json!({
                "isCrossRepository": true,
                "headRepositoryOwner": {"login": "Me"},
                "headRepository": {"name": "Fork-Name", "nameWithOwner": "Me/Fork-Name"},
            }),
            CommentCounts::default(),
        );
        assert_eq!(with_full.head_owner, "Me");
        assert_eq!(with_full.head_repo.as_deref(), Some("me/fork-name"));

        let with_name_only = transform(
            &json!({
                "isCrossRepository": true,
                "headRepositoryOwner": {"login": "Me"},
                "headRepository": {"name": "Fork-Name"},
            }),
            CommentCounts::default(),
        );
        assert_eq!(with_name_only.head_owner, "Me");
        assert_eq!(with_name_only.head_repo.as_deref(), Some("me/fork-name"));

        let deleted_fork = transform(
            &json!({
                "isCrossRepository": true,
                "headRepositoryOwner": {"login": "Me"},
                "headRepository": null,
            }),
            CommentCounts::default(),
        );
        assert_eq!(deleted_fork.head_owner, "Me");
        assert_eq!(deleted_fork.head_repo, None);
    }

    #[test]
    fn review_threads_are_counted() {
        let thread = |resolved: bool, comments: u64| json!({"isResolved": resolved, "comments": {"totalCount": comments}});
        let response = json!({"data": {"repository": {"pullRequest": {"reviewThreads": {"nodes": [
            thread(true, 3), thread(true, 1), thread(false, 1), thread(false, 2), thread(false, 5), {"isResolved": false},
        ]}}}}});
        assert_eq!(
            parse_comment_counts(&response.to_string()),
            CommentCounts { no_response: 2, unresolved: 2, resolved: 2 }
        );
        assert_eq!(parse_comment_counts("not json"), CommentCounts::default());
        assert_eq!(parse_comment_counts("{}"), CommentCounts::default());
        // Names go into the query as strings, whatever they hold.
        let query = threads_query("o\"wner", "repo", 7);
        assert!(
            query.contains(r#"repository(owner: "o\"wner", name: "repo")"#)
                && query.contains("pullRequest(number: 7)")
        );
    }

    #[test]
    fn answers_are_kept_for_a_while() {
        let mut cache = Cache::default();
        assert!(cache.is_stale("/repo", "main"));
        assert_eq!(cache.peek("/repo", "main"), None);
        cache.put("/repo", "main", None);
        assert!(!cache.is_stale("/repo", "main"));
        assert_eq!(cache.peek("/repo", "main"), Some(&None), "no pull request is an answer too");
        assert!(cache.is_stale("/repo", "other"));
        cache.clear();
        assert!(cache.is_stale("/repo", "main"));
    }

    #[test]
    fn open_branch_prs_queries_only_open_prs_for_github_origin() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let gh = dir.path().join("fake-gh");
        let log = dir.path().join("gh.log");
        std::fs::write(
            &gh,
            format!(
                r#"#!/bin/sh
printf '%s\n' "$*" >> '{}'
cat <<'JSON'
[
  {{"number": 12, "url": "https://github.com/acme/demo/pull/12", "title": "Draft feat", "state": "OPEN", "isDraft": true, "headRefName": "feat/bg", "isCrossRepository": false}},
  {{"number": 13, "url": "https://github.com/acme/demo/pull/13", "title": "Fork PR", "state": "OPEN", "isDraft": false, "headRefName": "main", "isCrossRepository": true}}
]
JSON
"#,
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();

        let tools = Tools {
            git: crate::vcs::Tool::new("git", None, Default::default()),
            jj: crate::vcs::Tool::new("jj", None, Default::default()),
            gh: crate::vcs::Tool::new(
                "gh",
                Some(gh.to_string_lossy().into_owned()),
                Default::default(),
            ),
        };
        let open = open_branch_prs_in(&tools, "acme/demo", &repo).unwrap();
        assert!(!open.truncated);
        assert_eq!(open.owner_repo, "acme/demo");
        assert_eq!(open.prs.len(), 1);
        assert_eq!(open.prs["feat/bg"].len(), 1);
        assert_eq!(open.prs["feat/bg"][0].number, 12);
        assert_eq!(open.prs["feat/bg"][0].state, PrState::Draft);
        assert!(!open.prs.contains_key("main"));

        let called = std::fs::read_to_string(&log).unwrap();
        assert!(called.contains("--repo acme/demo --state open"), "unexpected gh args: {called}");

        // When the raw JSON page (including fork PRs) reaches the page limit,
        // `truncated` is true so callers can fall back to `--head` per branch.
        let truncated = open_branch_prs_in_with_limit(&tools, "acme/demo", &repo, 2).unwrap();
        assert!(truncated.truncated);
        let targeted = open_branch_prs_for_head(&tools, "acme/demo", "feat/bg", &repo).unwrap();
        assert_eq!(targeted.len(), 1);
        assert_eq!(targeted[0].number, 12);
        let called = std::fs::read_to_string(&log).unwrap();
        assert!(
            called.contains("--limit 500") && called.contains("--head feat/bg"),
            "expected --limit 500 and --head fallback in: {called}"
        );
    }

    #[test]
    fn parse_open_branch_prs_keeps_multiple_open_prs_per_branch() {
        let listed = json!([
            {"number": 21, "url": "https://github.com/o/r/pull/21", "title": "To main", "state": "OPEN", "isDraft": false,
             "headRefName": "feature", "isCrossRepository": false},
            {"number": 20, "url": "https://github.com/o/r/pull/20", "title": "To release", "state": "OPEN", "isDraft": true,
             "headRefName": "feature", "isCrossRepository": false},
            {"number": 21, "url": "https://github.com/o/r/pull/21", "title": "Duplicate", "state": "OPEN", "isDraft": false,
             "headRefName": "feature", "isCrossRepository": false},
            {"number": 19, "url": "https://github.com/o/r/pull/19", "title": "Closed one", "state": "CLOSED", "isDraft": false,
             "headRefName": "feature", "isCrossRepository": false},
            {"number": 16, "url": "https://github.com/o/r/pull/16", "title": "Lowercase closed", "state": "closed", "isDraft": false,
             "headRefName": "feature", "isCrossRepository": false},
            {"number": 18, "url": "https://github.com/o/r/pull/18", "title": "Fork one", "state": "OPEN", "isDraft": false,
             "headRefName": "feature", "isCrossRepository": true},
            {"number": 17, "url": "https://github.com/o/r/pull/17", "title": "Merged", "state": "MERGED", "isDraft": false,
             "headRefName": "done", "isCrossRepository": false},
        ])
        .to_string();
        let prs = parse_open_branch_prs(&listed);
        assert_eq!(prs.len(), 1);
        let feature = &prs["feature"];
        assert_eq!(feature.len(), 2);
        assert_eq!((feature[0].number, feature[0].state), (21, PrState::Open));
        assert_eq!((feature[1].number, feature[1].state), (20, PrState::Draft));
        assert!(!prs.contains_key("done"));

        // `by_number` indexes all open/draft PRs including cross-repository fork PRs.
        let by_number = parse_open_branch_prs_by_number(&listed);
        assert_eq!(by_number.len(), 3);
        assert_eq!(by_number[&21].state, PrState::Open);
        assert_eq!(by_number[&20].state, PrState::Draft);
        assert_eq!(by_number[&18].title, "Fork one");
        assert!(!by_number.contains_key(&19));
        assert!(!by_number.contains_key(&17));
    }

    #[test]
    fn open_branch_pr_by_number_handles_open_draft_closed_and_errors() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let gh = dir.path().join("fake-gh-by-number");
        let log = dir.path().join("gh-by-number.log");
        std::fs::write(
            &gh,
            format!(
                r#"#!/bin/sh
printf '%s\n' "$*" >> '{}'
case "$3" in
  "10")
    echo '{{"number": 10, "url": "https://github.com/org/repo/pull/10", "title": "Open PR", "state": "OPEN", "isDraft": false}}'
    ;;
  "11")
    echo '{{"number": 11, "url": "", "title": "Draft PR", "state": "OPEN", "isDraft": true}}'
    ;;
  "12")
    echo '{{"number": 12, "url": "https://github.com/org/repo/pull/12", "title": "Merged PR", "state": "MERGED", "isDraft": false}}'
    ;;
  "13")
    echo '{{"number": 13, "title": "Missing state"}}'
    ;;
  *)
    exit 1
    ;;
esac
"#,
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();

        let tools = Tools {
            git: crate::vcs::Tool::new("git", None, Default::default()),
            jj: crate::vcs::Tool::new("jj", None, Default::default()),
            gh: crate::vcs::Tool::new(
                "gh",
                Some(gh.to_string_lossy().into_owned()),
                Default::default(),
            ),
        };

        let open = open_branch_pr_by_number(&tools, "org/repo", 10, &repo).unwrap().unwrap();
        assert_eq!(
            (open.number, open.url.as_str(), open.title.as_str(), open.state),
            (10, "https://github.com/org/repo/pull/10", "Open PR", PrState::Open)
        );

        let draft = open_branch_pr_by_number(&tools, "org/repo", 11, &repo).unwrap().unwrap();
        assert_eq!(
            (draft.number, draft.url.as_str(), draft.state),
            (11, "https://github.com/org/repo/pull/11", PrState::Draft)
        );

        assert_eq!(open_branch_pr_by_number(&tools, "org/repo", 12, &repo).unwrap(), None);
        assert!(open_branch_pr_by_number(&tools, "org/repo", 13, &repo).is_err());
        assert!(open_branch_pr_by_number(&tools, "org/repo", 99, &repo).is_err());
        assert_eq!(open_branch_pr_by_number(&tools, "org/repo", 0, &repo).unwrap(), None);

        // Malformed or credential-bearing slugs must be rejected before invoking `gh`.
        for bad in [
            "https://alice:secret123@github.com/org/repo",
            "-flag/repo",
            "org/-flag",
            "org/repo/extra",
            "org",
            "",
        ] {
            assert!(
                open_branch_pr_by_number(&tools, bad, 10, &repo).is_err(),
                "must reject invalid slug {bad:?}"
            );
        }
        let called = std::fs::read_to_string(&log).unwrap();
        assert!(
            !called.contains("secret123") && !called.contains("-flag"),
            "invalid slugs must never reach gh argv: {called}"
        );
    }
}
