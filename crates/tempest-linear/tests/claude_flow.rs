//! End-to-end tests for using Claude Code in JSON mode as a Linear data mule
//! (without any Linear OAuth token, API key, or network access).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::json;
use tempest_core::config::{AppConfig, IssueTracker, LinearRepoConfig, PathResolver, Paths};
use tempest_core::issue::{IssueProvider, IssueSource};
use tempest_linear::claude::{
    ClaudeInvocation, ClaudeOutput, ClaudeRunner, ProcessClaudeRunner, ScriptedClaudeRunner,
};
use tempest_linear::credentials::{MemoryStore, Saved};
use tempest_linear::{
    Account, Auth, CLAIM_ATTACHMENT_URL, ClaimOutcome, Connection, Credentials, DoneTransition,
    Endpoints, Error, IssueQuery, LinearClient, LinearIssueProvider, Mine, StateTransition,
};

fn claude_client(
    mcp_server: Option<&str>,
    account: Option<Account>,
    runner: Arc<ScriptedClaudeRunner>,
) -> (Auth, LinearClient) {
    let store = MemoryStore::with(Saved {
        credentials: Credentials::Claude { mcp_server: mcp_server.map(str::to_owned) },
        account,
    });
    let auth = Auth::new(Arc::new(store), Endpoints::at("http://127.0.0.1:9"));
    let client = LinearClient::with_claude_runner(auth.clone(), runner);
    (auth, client)
}

fn matt_account() -> Account {
    Account {
        name: "Matt".into(),
        email: "matt@example.com".into(),
        organization: "Acme".into(),
        url_key: "acme".into(),
    }
}

fn wire_summary(
    id: &str,
    title: &str,
    state_name: &str,
    state_type: &str,
    priority: f64,
) -> serde_json::Value {
    json!({
        "id": format!("uuid-{id}"),
        "identifier": id,
        "number": 0, // intentionally 0 to exercise derivation from identifier
        "title": title,
        "url": format!("https://linear.app/acme/issue/{id}/slug"),
        "updatedAt": "2026-12-08T12:00:00Z",
        "priority": priority,
        "state": { "id": format!("st-{state_type}"), "name": state_name, "type": state_type },
        "team": { "id": "team-1", "key": "", "name": "Tempest" }, // empty key derived from identifier
        "assigneeId": "u-1",
        "assigneeName": "Matt",
        "creatorId": "u-1",
        "creatorName": "Matt",
        "labels": ["feature", "linear"]
    })
}

fn wire_issue_core(id: &str, title: &str, state_name: &str, state_type: &str) -> serde_json::Value {
    json!({
        "summary": wire_summary(id, title, state_name, state_type, 2.0),
        "description": "Use Claude JSON mode as a Linear data mule.",
        "branchName": "matt/tem-39-claude-data-mule"
    })
}

fn team_states_json() -> serde_json::Value {
    json!([
        { "id": "st-unstarted", "name": "Todo", "type": "unstarted", "position": 1.0 },
        { "id": "st-started", "name": "In Progress", "type": "started", "position": 2.0 },
        { "id": "st-completed", "name": "Done", "type": "completed", "position": 3.0 },
        { "id": "st-canceled", "name": "Canceled", "type": "canceled", "position": 4.0 }
    ])
}

#[test]
fn claude_credentials_round_trip_and_auth_lifecycle() {
    let creds = Credentials::Claude { mcp_server: Some("work-linear".into()) };
    assert!(creds.has_write_scope());
    assert!(!creds.expires_within(0, 3600));
    assert_eq!(creds.authorization(), "");

    let saved = Saved { credentials: creds.clone(), account: Some(matt_account()) };
    let json_text = serde_json::to_string(&saved).unwrap();
    assert!(json_text.contains(r#""kind":"claude""#), "{json_text}");
    assert!(json_text.contains(r#""mcpServer":"work-linear""#), "{json_text}");
    assert_eq!(serde_json::from_str::<Saved>(&json_text).unwrap(), saved);

    let auth = Auth::new(Arc::new(MemoryStore::default()), Endpoints::at("http://127.0.0.1:9"));
    assert_eq!(auth.connection().unwrap(), Connection::NotConnected);
    assert!(!auth.has_write_scope().unwrap());

    // Saving an invalid custom MCP server name is rejected even outside Settings.
    assert!(
        auth.save(Credentials::Claude { mcp_server: Some("team,archive".into()) }, None).is_err()
    );

    auth.save(creds, Some(matt_account())).unwrap();
    assert_eq!(auth.connection().unwrap(), Connection::Claude(Some(matt_account())));
    assert!(auth.has_write_scope().unwrap());
    assert_eq!(auth.claude_mcp_server().unwrap().as_deref(), Some("work-linear"));

    auth.disconnect().unwrap();
    assert_eq!(auth.connection().unwrap(), Connection::NotConnected);
    assert_eq!(auth.claude_mcp_server().unwrap(), None);

    // A tampered stored mcpServer value is also rejected before invoking Claude.
    let tampered_store = MemoryStore::with(Saved {
        credentials: Credentials::Claude { mcp_server: Some("team,archive".into()) },
        account: None,
    });
    let tampered_auth = Auth::new(Arc::new(tampered_store), Endpoints::at("http://127.0.0.1:9"));
    assert!(tampered_auth.claude_mcp_server().is_err());
    let runner = Arc::new(ScriptedClaudeRunner::new(|_| panic!("must not invoke Claude")));
    let tampered_client = LinearClient::with_claude_runner(tampered_auth, runner);
    assert!(tampered_client.viewer().is_err());
}

#[test]
fn claude_fetches_viewer_issues_comments_teams_and_handles_paging_and_comment_errors() {
    let search_calls = Arc::new(AtomicUsize::new(0));
    let search_calls_clone = search_calls.clone();
    let fail_comments = Arc::new(AtomicBool::new(false));
    let fail_comments_flag = fail_comments.clone();
    let runner = Arc::new(ScriptedClaudeRunner::new(move |inv| {
        let prompt = &inv.stdin;
        if prompt.contains("currently authenticated Linear user") {
            Ok(ScriptedClaudeRunner::structured_ok(json!({
                "ok": true,
                "error": null,
                "viewer": {
                    "id": "u-1",
                    "name": "Matt",
                    "email": "matt@example.com",
                    "organizationName": "Acme",
                    "urlKey": "Acme"
                }
            })))
        } else if prompt.contains("Fetch the Linear issue identified by `issueId`") {
            if prompt.contains("TEM-404") {
                Ok(ScriptedClaudeRunner::structured_ok(json!({
                    "ok": true,
                    "error": null,
                    "found": false,
                    "issue": null
                })))
            } else if prompt.contains("TEM-WRONG") {
                // Wrong identifier returned for request -> must be rejected!
                Ok(ScriptedClaudeRunner::structured_ok(json!({
                    "ok": true,
                    "error": null,
                    "found": true,
                    "issue": wire_issue_core("TEM-93", "Wrong Ticket", "Todo", "unstarted")
                })))
            } else if prompt.contains(r#""TEM-40""#) {
                let mut issue = wire_issue_core("TEM-40", "No Address", "Todo", "unstarted");
                issue["summary"]["url"] = json!("");
                Ok(ScriptedClaudeRunner::structured_ok(json!({
                    "ok": true,
                    "error": null,
                    "found": true,
                    "issue": issue
                })))
            } else {
                Ok(ScriptedClaudeRunner::structured_ok(json!({
                    "ok": true,
                    "error": null,
                    "found": true,
                    "issue": wire_issue_core("TEM-39", "Claude as a Linear Data Mule", "Todo", "unstarted")
                })))
            }
        } else if prompt.contains("Fetch the comments on the Linear issue") {
            if fail_comments_flag.load(Ordering::SeqCst) {
                return Ok(ScriptedClaudeRunner::structured_ok(json!({
                    "ok": false,
                    "error": "comments timeout",
                    "comments": [],
                    "truncated": false
                })));
            }
            // Return 202 comments including a duplicate ID to verify dedup & 200 cap.
            let mut comments = Vec::new();
            for idx in 1..=201 {
                comments.push(json!({
                    "id": format!("c-{idx}"),
                    "body": format!("Comment {idx}"),
                    "quotedText": if idx == 1 { json!("data mule") } else { json!(null) },
                    "createdAt": "2026-12-08T12:10:00Z",
                    "resolvedAt": null,
                    "resolved": idx == 1,
                    "author": "Alice",
                    "parentId": null
                }));
            }
            // Duplicate of c-1 at the end
            comments.push(json!({
                "id": "c-1",
                "body": "Duplicate",
                "quotedText": null,
                "createdAt": "2026-12-08T12:11:00Z",
                "resolvedAt": null,
                "resolved": false,
                "author": "Alice",
                "parentId": null
            }));
            Ok(ScriptedClaudeRunner::structured_ok(json!({
                "ok": true,
                "error": null,
                "comments": comments,
                "truncated": false
            })))
        } else if prompt.contains("Search Linear issues") {
            let page = search_calls_clone.fetch_add(1, Ordering::SeqCst);
            if page == 0 {
                // Page 1 contains ONLY a completed issue (filtered out locally), plus a fresh cursor.
                // Paging MUST continue to page 2 instead of stopping early!
                Ok(ScriptedClaudeRunner::structured_ok(json!({
                    "ok": true,
                    "error": null,
                    "viewerId": "u-1",
                    "issues": [
                        wire_summary("TEM-10", "Already Finished", "Done", "completed", 1.0)
                    ],
                    "nextCursor": "cursor-page-2"
                })))
            } else {
                // Page 2 contains an open issue with a repeated cursor (stops after this page).
                Ok(ScriptedClaudeRunner::structured_ok(json!({
                    "ok": true,
                    "error": null,
                    "viewerId": "u-1",
                    "issues": [
                        wire_summary("TEM-39", "Claude as a Linear Data Mule", "Todo", "unstarted", 2.0)
                    ],
                    "nextCursor": "cursor-page-2"
                })))
            }
        } else if prompt.contains("List all Linear teams") {
            Ok(ScriptedClaudeRunner::structured_ok(json!({
                "ok": true,
                "error": null,
                "teams": [
                    {
                        "id": "t-2",
                        "key": "ZZZ",
                        "name": "Zebra",
                        "states": [
                            { "id": "s-1", "name": "Todo", "type": "UNSTARTED", "position": null },
                            { "id": "s-4", "name": "Backlog", "type": "backlog", "position": null },
                            { "id": "s-5", "name": "Ready", "type": "unstarted", "position": null }
                        ]
                    },
                    {
                        "id": "t-1",
                        "key": "TEM",
                        "name": "Tempest",
                        "states": [
                            { "id": "s-2", "name": "In Progress", "type": "started", "position": 2.0 },
                            { "id": "s-3", "name": "Done", "type": "completed", "position": 3.0 }
                        ]
                    }
                ]
            })))
        } else {
            panic!("unexpected prompt: {prompt}");
        }
    }));

    let (_auth, client) = claude_client(Some("corp-linear"), Some(matt_account()), runner.clone());

    // Viewer check
    let viewer = client.viewer().unwrap();
    assert_eq!(viewer.name, "Matt");
    assert_eq!(viewer.organization.name, "Acme");
    assert_eq!(viewer.organization.url_key, "acme");

    // Issue + comments via IssueProvider (comments deduped & capped at 200 with truncated=true)
    let provider = LinearIssueProvider::new(client.clone());
    let tem39 = tempest_core::issue::linear::parse_linear_target("tem-39").unwrap();
    let detail = provider.fetch_issue(Path::new("/"), &tem39).unwrap();
    assert_eq!(detail.source, IssueSource::Linear);
    assert_eq!(detail.number, 39);
    assert_eq!(detail.identifier.as_deref(), Some("TEM-39"));
    assert_eq!(detail.branch_name(), "matt/tem-39-claude-data-mule");
    assert_eq!(detail.comments.len(), 200);
    assert!(detail.comments_truncated);
    assert_eq!(detail.comments[0].author, "Alice");
    assert!(detail.comments[0].resolved);
    assert_eq!(detail.comments[0].quoted_text.as_deref(), Some("data mule"));

    // Comment fetch failure does NOT hide the issue or block worktree creation!
    fail_comments.store(true, Ordering::SeqCst);
    let detail_no_comments = provider.fetch_issue(Path::new("/"), &tem39).unwrap();
    assert_eq!(detail_no_comments.identifier.as_deref(), Some("TEM-39"));
    assert!(detail_no_comments.comments.is_empty());
    fail_comments.store(false, Ordering::SeqCst);

    // Wrong identifier returned by Claude is rejected
    let wrong_id = client.issue("TEM-WRONG").unwrap_err().to_string();
    assert!(wrong_id.contains("TEM-93") && wrong_id.contains("TEM-WRONG"), "{wrong_id}");

    // Missing issue
    let missing = tempest_core::issue::linear::parse_linear_target("TEM-404").unwrap();
    assert_eq!(
        provider.fetch_issue(Path::new("/"), &missing).unwrap_err(),
        "No Linear issue TEM-404 found."
    );

    // F17: A saved non-identifier link (such as one holding an old HTTP API
    // key) is neither sent to Claude nor echoed in the not-found error.
    let legacy_key = tempest_core::issue::LinkedIssue {
        source: IssueSource::Linear,
        number: 0,
        title: String::new(),
        url: String::new(),
        repo_slug: None,
        identifier: Some("lin_api_OldExample123".into()),
    };
    let error = provider.fetch_with_warning(&legacy_key.reference()).unwrap_err();
    assert_eq!(error, "No Linear issue [REDACTED] found.");
    assert!(!error.contains("lin_api_OldExample123"), "{error}");

    // Workspace mismatch rejected by IssueProvider
    let wrong_ws = tempest_core::issue::linear::parse_linear_target(
        "https://linear.app/other/issue/TEM-39/slug",
    )
    .unwrap();
    assert!(
        provider.fetch_issue(Path::new("/"), &wrong_ws).unwrap_err().contains("other workspace")
    );

    // So is an issue that comes without its address, as it could be another
    // workspace's. Without a link there is no workspace to go by.
    let link = "https://linear.app/acme/issue/TEM-40/slug";
    let linked = tempest_core::issue::linear::parse_linear_target(link).unwrap();
    let error = provider.fetch_issue(Path::new("/"), &linked).unwrap_err();
    assert!(error.contains("did not say which workspace the TEM-40"), "{error}");
    let typed = tempest_core::issue::linear::parse_linear_target("TEM-40").unwrap();
    assert_eq!(provider.fetch_issue(Path::new("/"), &typed).unwrap().title, "No Address");

    // Picker search: page 1 is completely filtered out, yet paging continues to page 2 and finds TEM-39!
    let listed = provider.list_open_issues(Path::new("/")).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].label(), "TEM-39");
    assert_eq!(search_calls.load(Ordering::SeqCst), 2);

    // Teams sorted by key, state types normalized lowercase
    let teams = client.list_teams().unwrap();
    assert_eq!(teams.len(), 2);
    assert_eq!(teams[0].key, "TEM");
    assert_eq!(teams[1].key, "ZZZ");
    assert_eq!(teams[1].states.nodes[0].kind, "unstarted");
    // The Linear connector may not expose state positions (TEM-41): null
    // positions fall back to the order Claude listed the states in.
    let order: Vec<&str> = teams[1].sorted_states().iter().map(|s| s.name.as_str()).collect();
    assert_eq!(order, ["Backlog", "Todo", "Ready"]);

    // Verify every invocation carried the custom MCP server allow rule and safety flags
    for inv in runner.invocations() {
        let idx = inv.command.iter().position(|a| a == "--allowedTools").unwrap();
        assert!(inv.command[idx + 1].contains("mcp__corp-linear__*"));
        assert!(inv.command.windows(2).any(|w| w == ["--permission-mode", "dontAsk"]));
        assert!(inv.command.windows(2).any(|w| w == ["--tools", ""]));
        assert!(inv.command.contains(&"--no-session-persistence".to_owned()));
    }

    // Raw GraphQL query returns a clear error while in Claude mode
    let raw_err =
        client.query::<serde_json::Value>("query { viewer { id } }", json!({})).unwrap_err();
    assert!(raw_err.to_string().contains("while connected via Claude"), "{raw_err}");
}

#[test]
fn claude_updates_states_claims_with_verification_and_moves_to_done_safely() {
    let surviving_claim =
        Arc::new(std::sync::Mutex::new(Some(("claim-1".to_owned(), "inst-1".to_owned()))));
    let surviving_clone = surviving_claim.clone();
    let fail_update_state = Arc::new(AtomicBool::new(false));
    let fail_update_flag = fail_update_state.clone();
    let return_unchanged_state = Arc::new(AtomicBool::new(false));
    let unchanged_flag = return_unchanged_state.clone();
    let rollback_called = Arc::new(AtomicBool::new(false));
    let rollback_flag = rollback_called.clone();
    let deleted_attachment = Arc::new(AtomicBool::new(false));
    let deleted_flag = deleted_attachment.clone();

    let runner = Arc::new(ScriptedClaudeRunner::new(move |inv| {
        let prompt = &inv.stdin;
        if prompt.contains("Read-only lookup: fetch the Linear issue") {
            if prompt.contains("TEM-40") {
                Ok(ScriptedClaudeRunner::structured_ok(json!({
                    "ok": true,
                    "error": null,
                    "found": true,
                    "issue": wire_issue_core("TEM-40", "Already started", "In Progress", "started"),
                    "teamStates": team_states_json(),
                    "attachments": []
                })))
            } else if prompt.contains("TEM-99") {
                Ok(ScriptedClaudeRunner::structured_ok(json!({
                    "ok": true,
                    "error": null,
                    "found": true,
                    "issue": wire_issue_core("TEM-99", "Already Canceled", "Canceled", "canceled"),
                    "teamStates": team_states_json(),
                    "attachments": []
                })))
            } else if prompt.contains("TEM-NOURL") {
                let mut core =
                    wire_issue_core("TEM-NOURL", "Missing URL", "In Progress", "started");
                core["summary"]["url"] = json!("");
                Ok(ScriptedClaudeRunner::structured_ok(json!({
                    "ok": true,
                    "error": null,
                    "found": true,
                    "issue": core,
                    "teamStates": team_states_json(),
                    "attachments": []
                })))
            } else {
                Ok(ScriptedClaudeRunner::structured_ok(json!({
                    "ok": true,
                    "error": null,
                    "found": true,
                    "issue": wire_issue_core("TEM-39", "Claude Data Mule", "Todo", "unstarted"),
                    "teamStates": team_states_json(),
                    "attachments": [
                        {
                            "id": "att-1",
                            "url": CLAIM_ATTACHMENT_URL,
                            "claimId": "claim-1",
                            "instanceId": "inst-1"
                        }
                    ]
                })))
            }
        } else if prompt.contains("Create or replace a Linear attachment") {
            Ok(ScriptedClaudeRunner::structured_ok(json!({
                "ok": true,
                "error": null,
                "attachmentId": "att-1"
            })))
        } else if prompt.contains("Read-only lookup: list the attachments") {
            let guard = surviving_clone.lock().unwrap();
            let attachments = match &*guard {
                Some((cid, iid)) => json!([{
                    "id": "att-1",
                    "url": CLAIM_ATTACHMENT_URL,
                    "claimId": cid,
                    "instanceId": iid
                }]),
                None => json!([]),
            };
            Ok(ScriptedClaudeRunner::structured_ok(json!({
                "ok": true,
                "error": null,
                "found": true,
                "attachments": attachments
            })))
        } else if prompt.contains("Delete the Linear attachment") {
            deleted_flag.store(true, Ordering::SeqCst);
            Ok(ScriptedClaudeRunner::structured_ok(json!({
                "ok": true,
                "error": null
            })))
        } else if prompt.contains("Update the Linear issue identified by `issueId`") {
            if prompt.contains("\"st-unstarted\"") {
                rollback_flag.store(true, Ordering::SeqCst);
                return Ok(ScriptedClaudeRunner::structured_ok(json!({
                    "ok": true,
                    "error": null,
                    "issue": wire_issue_core("TEM-39", "Claude Data Mule", "Todo", "unstarted")
                })));
            }
            if fail_update_flag.load(Ordering::SeqCst) {
                return Ok(ScriptedClaudeRunner::structured_ok(json!({
                    "ok": false,
                    "error": "simulated update failure",
                    "issue": null
                })));
            }
            if unchanged_flag.load(Ordering::SeqCst) {
                // Contradictory reply: state name matches "In Progress", but state ID
                // still contradicts requested "st-started"!
                let mut core =
                    wire_issue_core("TEM-39", "Claude Data Mule", "In Progress", "started");
                core["summary"]["state"]["id"] = json!("st-wrong");
                return Ok(ScriptedClaudeRunner::structured_ok(json!({
                    "ok": true,
                    "error": null,
                    "issue": core
                })));
            }
            let (state_name, state_type) = if prompt.contains("\"st-completed\"") {
                ("Done", "completed")
            } else {
                ("In Progress", "started")
            };
            Ok(ScriptedClaudeRunner::structured_ok(json!({
                "ok": true,
                "error": null,
                "issue": wire_issue_core("TEM-39", "Claude Data Mule", state_name, state_type)
            })))
        } else if prompt.contains("Fetch the comments on the Linear issue") {
            Ok(ScriptedClaudeRunner::structured_ok(json!({
                "ok": true,
                "error": null,
                "comments": [
                    {
                        "id": "c-1",
                        "body": "Keep local tools off.",
                        "quotedText": null,
                        "createdAt": "2026-12-08T12:05:00Z",
                        "resolvedAt": null,
                        "resolved": false,
                        "author": "Alice",
                        "parentId": null
                    }
                ],
                "truncated": false
            })))
        } else if prompt.contains("Search Linear issues") {
            Ok(ScriptedClaudeRunner::structured_ok(json!({
                "ok": true,
                "error": null,
                "viewerId": "u-1",
                "issues": [
                    wire_summary("TEM-50", "Low", "Todo", "unstarted", 4.0),
                    wire_summary("TEM-39", "High", "Todo", "unstarted", 2.0),
                    wire_summary("TEM-12", "Other Status", "Backlog", "backlog", 1.0)
                ],
                "nextCursor": null
            })))
        } else {
            panic!("unexpected prompt: {prompt}");
        }
    }));

    let (_auth, client) = claude_client(None, Some(matt_account()), runner);

    // Move by name (success, missing state, and contradictory unchanged-state rejection)
    let moved = client.update_issue_state_by_name("TEM-39", "In Progress").unwrap();
    match moved {
        StateTransition::Moved { issue, previous_state } => {
            assert_eq!(previous_state, "Todo");
            assert_eq!(issue.summary.state.name, "In Progress");
        }
        other => panic!("expected Moved, got {other:?}"),
    }
    let missing = client.update_issue_state_by_name("TEM-39", "Missing").unwrap_err();
    assert!(matches!(missing, Error::MissingWorkflowState { .. }), "{missing:?}");

    return_unchanged_state.store(true, Ordering::SeqCst);
    let unchanged_err = client.update_issue_state_by_name("TEM-39", "In Progress").unwrap_err();
    assert!(unchanged_err.to_string().contains("remained in"), "{unchanged_err}");
    return_unchanged_state.store(false, Ordering::SeqCst);

    // Claim for auto-pickup with a multi-byte UTF-8 instance ID (must not panic)
    let claimed = client
        .claim_issue_for_worktree(
            "TEM-39",
            "Todo",
            Some("In Progress"),
            "1234567é-inst",
            "claim-1",
            Duration::ZERO,
        )
        .unwrap();
    match claimed {
        ClaimOutcome::Claimed { issue, previous_state_id, claim_attachment_id, .. } => {
            assert_eq!(issue.summary.identifier, "TEM-39");
            assert_eq!(previous_state_id.as_deref(), Some("st-unstarted"));
            assert_eq!(claim_attachment_id.as_deref(), Some("att-1"));
            assert_eq!(issue.comments.len(), 1);
        }
        other => panic!("expected Claimed, got {other:?}"),
    }

    // Competing instance overwrote the claim attachment -> yields ClaimedByAnother!
    *surviving_claim.lock().unwrap() = Some(("other-claim".into(), "other-inst".into()));
    let lost = client
        .claim_issue_for_worktree(
            "TEM-39",
            "Todo",
            Some("In Progress"),
            "inst-1",
            "claim-1",
            Duration::ZERO,
        )
        .unwrap();
    assert!(
        matches!(lost, ClaimOutcome::ClaimedByAnother { winner_instance: Some(ref w) } if w == "other-inst"),
        "{lost:?}"
    );
    *surviving_claim.lock().unwrap() = Some(("claim-1".into(), "inst-1".into()));

    // If update_issue_state fails during claim, previous state AND attachment are rolled back!
    fail_update_state.store(true, Ordering::SeqCst);
    rollback_called.store(false, Ordering::SeqCst);
    deleted_attachment.store(false, Ordering::SeqCst);
    assert!(
        client
            .claim_issue_for_worktree(
                "TEM-39",
                "Todo",
                Some("In Progress"),
                "inst-1",
                "claim-1",
                Duration::ZERO,
            )
            .is_err()
    );
    assert!(rollback_called.load(Ordering::SeqCst), "must restore previous state on claim failure");
    assert!(
        deleted_attachment.load(Ordering::SeqCst),
        "must delete claim attachment on claim failure"
    );
    fail_update_state.store(false, Ordering::SeqCst);

    // Already In Progress -> NoLongerAvailable
    let taken = client
        .claim_issue_for_worktree(
            "TEM-40",
            "Todo",
            Some("In Progress"),
            "inst-1",
            "claim-2",
            Duration::ZERO,
        )
        .unwrap();
    assert!(
        matches!(taken, ClaimOutcome::NoLongerAvailable { current_state } if current_state == "In Progress")
    );

    // Move to Done: normal (cleans up claim attachment), terminal skipped, workspace mismatch, and empty URL rejected BEFORE mutation!
    deleted_attachment.store(false, Ordering::SeqCst);
    let done: DoneTransition =
        client.update_issue_state_to_done("TEM-39", Some("acme"), "Done").unwrap();
    assert!(matches!(done.transition, StateTransition::Moved { .. }));
    assert!(deleted_attachment.load(Ordering::SeqCst));

    let skipped = client.update_issue_state_to_done("TEM-99", Some("acme"), "Done").unwrap();
    assert!(matches!(skipped.transition, StateTransition::SkippedTerminal { .. }));

    let mismatch =
        client.update_issue_state_to_done("TEM-39", Some("wrong-ws"), "Done").unwrap_err();
    assert!(mismatch.to_string().contains("wrong-ws"), "{mismatch}");

    let missing_url =
        client.update_issue_state_to_done("TEM-NOURL", Some("acme"), "Done").unwrap_err();
    assert!(missing_url.to_string().contains("acme"), "{missing_url}");

    // find_available_issues filters by available status and sorts by priority
    let cfg = LinearRepoConfig {
        team_key: Some("TEM".into()),
        label: Some("linear".into()),
        available_status: Some("Todo".into()),
        ..Default::default()
    };
    let avail = client.find_available_issues(&cfg).unwrap();
    assert_eq!(avail.len(), 2);
    assert_eq!(avail[0].identifier, "TEM-39");
    assert_eq!(avail[1].identifier, "TEM-50");
}

/// Asked to mark an issue as claimed, Claude can answer that its connector
/// cannot. Nothing has been changed then, so the claim can still be stopped.
#[test]
fn a_claude_claim_can_be_stopped_until_something_was_changed() {
    let stopped = Arc::new(AtomicBool::new(false));
    let supported = Arc::new(AtomicBool::new(false));
    let (asked, moved) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let runner = {
        let (stopped, supported) = (stopped.clone(), supported.clone());
        let (asked, moved) = (asked.clone(), moved.clone());
        Arc::new(ScriptedClaudeRunner::new(move |inv| {
            let prompt = &inv.stdin;
            let reply = if prompt.contains("Read-only lookup: fetch the Linear issue") {
                json!({
                    "ok": true,
                    "error": null,
                    "found": true,
                    "issue": wire_issue_core("TEM-43", "Task", "Todo", "unstarted"),
                    "teamStates": team_states_json(),
                    "attachments": []
                })
            } else if prompt.contains("Create or replace a Linear attachment") {
                asked.fetch_add(1, Ordering::SeqCst);
                stopped.store(true, Ordering::SeqCst);
                let supported = supported.load(Ordering::SeqCst);
                json!({
                    "ok": true,
                    "error": null,
                    "supported": supported,
                    "attachmentId": supported.then_some("att-1")
                })
            } else if prompt.contains("Read-only lookup: list the attachments") {
                json!({
                    "ok": true,
                    "error": null,
                    "supported": false,
                    "found": true,
                    "attachments": []
                })
            } else if prompt.contains("Update the Linear issue identified by `issueId`") {
                moved.fetch_add(1, Ordering::SeqCst);
                json!({
                    "ok": true,
                    "error": null,
                    "issue": wire_issue_core("TEM-43", "Task", "In Progress", "started")
                })
            } else if prompt.contains("Fetch the comments on the Linear issue") {
                json!({ "ok": true, "error": null, "comments": [], "truncated": false })
            } else {
                panic!("unexpected prompt: {prompt}");
            };
            Ok(ScriptedClaudeRunner::structured_ok(reply))
        }))
    };
    let (auth, client) = claude_client(None, Some(matt_account()), runner);
    let claim_for = |target: &str| {
        client
            .claim_issue_for_worktree_unless(
                "TEM-43",
                "Todo",
                Some(target),
                "inst-1",
                "claim-1",
                Duration::ZERO,
                || stopped.load(Ordering::SeqCst),
            )
            .unwrap()
    };

    let claim = || claim_for("In Progress");

    // Stopped while Claude finds out that it cannot add the attachment.
    assert_eq!(claim(), ClaimOutcome::Stopped);
    // From then on the status change comes first, and is not made either.
    assert_eq!(claim(), ClaimOutcome::Stopped);
    // The same if the issue has that status already: nothing is changed.
    assert_eq!(claim_for("Todo"), ClaimOutcome::Stopped);
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    assert_eq!(moved.load(Ordering::SeqCst), 0);

    // Stopped while Claude does add it: the claim is carried through.
    auth.save(Credentials::Claude { mcp_server: None }, Some(matt_account())).unwrap();
    supported.store(true, Ordering::SeqCst);
    stopped.store(false, Ordering::SeqCst);
    assert!(matches!(claim(), ClaimOutcome::Claimed { claim_attachment_id: Some(_), .. }));
    assert!(stopped.load(Ordering::SeqCst));
    assert_eq!(moved.load(Ordering::SeqCst), 1);
}

/// When pickup is switched off, counted in requests to Claude: the issue is
/// looked up in the first.
#[derive(Clone, Copy, Debug, PartialEq)]
enum StopDuring {
    /// Tempest gets ready to start Claude for this request.
    Preparing(usize),
    /// Claude, here too old for one of the flags, refuses it for this request
    /// and is to be started without it.
    FlagRefused(usize),
    /// Claude carries out this request. `claude` cannot be found for the next.
    Answering(usize),
}

/// A `claude` during one of whose requests pickup is switched off.
#[derive(Debug)]
struct StoppingClaude {
    scripted: ScriptedClaudeRunner,
    stop: StopDuring,
    requests: AtomicUsize,
    stopped: AtomicBool,
}

impl StoppingClaude {
    fn stop_if(&self, now: StopDuring) {
        if self.stop == now {
            self.stopped.store(true, Ordering::SeqCst);
        }
    }

    /// How many of the requests Claude carried out have `text` in the prompt.
    fn carried_out(&self, text: &str) -> usize {
        self.scripted.invocations().iter().filter(|inv| inv.stdin.contains(text)).count()
    }
}

impl ClaudeRunner for StoppingClaude {
    fn resolve_binary(&self) -> tempest_linear::Result<String> {
        let request = self.requests.fetch_add(1, Ordering::SeqCst) + 1;
        self.stop_if(StopDuring::Preparing(request));
        if self.stop == StopDuring::Answering(request - 1) {
            return Err(Error::Api(IssueTracker::Linear, "claude is not there".into()));
        }
        self.scripted.resolve_binary()
    }

    fn build_env(&self) -> BTreeMap<String, String> {
        self.scripted.build_env()
    }

    fn working_dir(&self) -> Option<std::path::PathBuf> {
        self.scripted.working_dir()
    }

    fn run(
        &self,
        invocation: &ClaudeInvocation,
        timeout: Duration,
    ) -> tempest_linear::Result<ClaudeOutput> {
        let too_old = matches!(self.stop, StopDuring::FlagRefused(_));
        if too_old && invocation.command.iter().any(|arg| arg == "--json-schema") {
            self.stop_if(StopDuring::FlagRefused(self.requests.load(Ordering::SeqCst)));
            return Ok(ClaudeOutput {
                stderr: "error: unknown option '--json-schema'".into(),
                exit_code: Some(1),
                ..Default::default()
            });
        }
        self.stop_if(StopDuring::Answering(self.requests.load(Ordering::SeqCst)));
        self.scripted.run(invocation, timeout)
    }
}

/// Getting ready to start Claude can take a while, and so can starting it
/// again without a flag it refused. Pickup switched off meanwhile still counts.
#[test]
fn a_claude_claim_stopped_before_claude_has_the_first_change_changes_nothing() {
    const ATTACH: &str = "Create or replace a Linear attachment";
    const MOVE: &str = "Update the Linear issue identified by `issueId`";
    let claim = |attachments: bool, stop: StopDuring| {
        let scripted = ScriptedClaudeRunner::new(move |inv| {
            let prompt = &inv.stdin;
            let reply = if prompt.contains("Read-only lookup: fetch the Linear issue") {
                json!({
                    "ok": true,
                    "error": null,
                    "found": true,
                    "issue": wire_issue_core("TEM-43", "Task", "Todo", "unstarted"),
                    "teamStates": team_states_json(),
                    "attachments": []
                })
            } else if prompt.contains(ATTACH) {
                json!({
                    "ok": true,
                    "error": null,
                    "supported": attachments,
                    "attachmentId": attachments.then_some("att-1")
                })
            } else if prompt.contains("Read-only lookup: list the attachments") {
                json!({
                    "ok": true,
                    "error": null,
                    "supported": false,
                    "found": true,
                    "attachments": []
                })
            } else if prompt.contains(MOVE) {
                json!({
                    "ok": true,
                    "error": null,
                    "issue": wire_issue_core("TEM-43", "Task", "In Progress", "started")
                })
            } else if prompt.contains("Fetch the comments on the Linear issue") {
                json!({ "ok": true, "error": null, "comments": [], "truncated": false })
            } else {
                panic!("unexpected prompt: {prompt}");
            };
            Ok(ScriptedClaudeRunner::structured_ok(reply))
        });
        let runner = Arc::new(StoppingClaude {
            scripted,
            stop,
            requests: AtomicUsize::new(0),
            stopped: AtomicBool::new(false),
        });
        let store = MemoryStore::with(Saved {
            credentials: Credentials::Claude { mcp_server: None },
            account: Some(matt_account()),
        });
        let auth = Auth::new(Arc::new(store), Endpoints::at("http://127.0.0.1:9"));
        let outcome = LinearClient::with_claude_runner(auth, runner.clone())
            .claim_issue_for_worktree_unless(
                "TEM-43",
                "Todo",
                Some("In Progress"),
                "inst-1",
                "claim-1",
                Duration::ZERO,
                || runner.stopped.load(Ordering::SeqCst),
            )
            .unwrap();
        assert!(runner.stopped.load(Ordering::SeqCst), "{stop:?} came");
        (outcome, runner.carried_out(ATTACH), runner.carried_out(MOVE))
    };

    // The attachment is the first change.
    for stop in [StopDuring::Preparing(2), StopDuring::FlagRefused(2)] {
        assert_eq!(claim(true, stop), (ClaimOutcome::Stopped, 0, 0), "{stop:?}");
    }
    for stop in [StopDuring::Preparing(3), StopDuring::FlagRefused(3)] {
        // Claude answered that it cannot add one, so the new status is.
        assert_eq!(claim(false, stop), (ClaimOutcome::Stopped, 1, 0), "{stop:?}");
        // With its attachment the issue is claimed, and that is carried through.
        let (outcome, attached, moved) = claim(true, stop);
        assert!(matches!(outcome, ClaimOutcome::Claimed { .. }), "{stop:?}: {outcome:?}");
        assert_eq!((attached, moved), (1, 1), "{stop:?}");
    }
    // Already stopped, Tempest does not get ready for the first change. If that
    // failed, the claim would be rolled back, which writes the old status.
    for (stop, attached) in [(StopDuring::Answering(1), 0), (StopDuring::Answering(2), 1)] {
        assert_eq!(claim(false, stop), (ClaimOutcome::Stopped, attached, 0), "{stop:?}");
    }
}

#[test]
fn claude_claims_without_attachments_when_connector_does_not_support_them() {
    let upsert_calls = Arc::new(AtomicUsize::new(0));
    let upsert_calls_clone = upsert_calls.clone();
    let read_att_calls = Arc::new(AtomicUsize::new(0));
    let read_att_calls_clone = read_att_calls.clone();
    let delete_calls = Arc::new(AtomicUsize::new(0));
    let delete_calls_clone = delete_calls.clone();
    let rollback_called = Arc::new(AtomicBool::new(false));
    let rollback_flag = rollback_called.clone();
    let fail_update = Arc::new(AtomicBool::new(false));
    let fail_update_flag = fail_update.clone();
    let fail_upsert = Arc::new(AtomicBool::new(false));
    let fail_upsert_flag = fail_upsert.clone();
    let upsert_supported = Arc::new(AtomicBool::new(false));
    let upsert_supported_flag = upsert_supported.clone();
    let read_supported = Arc::new(AtomicBool::new(false));
    let read_supported_flag = read_supported.clone();

    let runner = Arc::new(ScriptedClaudeRunner::new(move |inv| {
        let prompt = &inv.stdin;
        if prompt.contains("Read-only lookup: fetch the Linear issue") {
            let id = if prompt.contains("TEM-42") { "TEM-42" } else { "TEM-41" };
            Ok(ScriptedClaudeRunner::structured_ok(json!({
                "ok": true,
                "error": null,
                "found": true,
                "issue": wire_issue_core(id, "No attachment support", "Todo", "unstarted"),
                "teamStates": team_states_json(),
                "attachments": []
            })))
        } else if prompt.contains("Create or replace a Linear attachment") {
            upsert_calls_clone.fetch_add(1, Ordering::SeqCst);
            if fail_upsert_flag.load(Ordering::SeqCst) {
                return Ok(ScriptedClaudeRunner::structured_ok(json!({
                    "ok": false,
                    "error": "rate limit exceeded",
                    "supported": true,
                    "attachmentId": null
                })));
            }
            if upsert_supported_flag.load(Ordering::SeqCst) {
                Ok(ScriptedClaudeRunner::structured_ok(json!({
                    "ok": true,
                    "error": null,
                    "supported": true,
                    "attachmentId": "att-temp-1"
                })))
            } else {
                Ok(ScriptedClaudeRunner::structured_ok(json!({
                    "ok": true,
                    "error": null,
                    "supported": false,
                    "attachmentId": null
                })))
            }
        } else if prompt.contains("Read-only lookup: list the attachments") {
            read_att_calls_clone.fetch_add(1, Ordering::SeqCst);
            if read_supported_flag.load(Ordering::SeqCst) {
                Ok(ScriptedClaudeRunner::structured_ok(json!({
                    "ok": true,
                    "error": null,
                    "supported": true,
                    "found": true,
                    "attachments": []
                })))
            } else {
                Ok(ScriptedClaudeRunner::structured_ok(json!({
                    "ok": true,
                    "error": null,
                    "supported": false,
                    "found": true,
                    "attachments": []
                })))
            }
        } else if prompt.contains("Delete the Linear attachment") {
            delete_calls_clone.fetch_add(1, Ordering::SeqCst);
            Ok(ScriptedClaudeRunner::structured_ok(json!({
                "ok": true,
                "error": null
            })))
        } else if prompt.contains("Update the Linear issue identified by `issueId`") {
            let id = if prompt.contains("TEM-42") { "TEM-42" } else { "TEM-41" };
            if prompt.contains("\"st-unstarted\"") {
                rollback_flag.store(true, Ordering::SeqCst);
                return Ok(ScriptedClaudeRunner::structured_ok(json!({
                    "ok": true,
                    "error": null,
                    "issue": wire_issue_core(id, "No attachment support", "Todo", "unstarted")
                })));
            }
            if fail_update_flag.load(Ordering::SeqCst) {
                return Ok(ScriptedClaudeRunner::structured_ok(json!({
                    "ok": false,
                    "error": "transient update error",
                    "issue": null
                })));
            }
            Ok(ScriptedClaudeRunner::structured_ok(json!({
                "ok": true,
                "error": null,
                "issue": wire_issue_core(id, "No attachment support", "In Progress", "started")
            })))
        } else if prompt.contains("Fetch the comments on the Linear issue") {
            Ok(ScriptedClaudeRunner::structured_ok(json!({
                "ok": true,
                "error": null,
                "comments": [],
                "truncated": false
            })))
        } else {
            panic!("unexpected prompt: {prompt}");
        }
    }));

    let (auth, client) = claude_client(None, Some(matt_account()), runner);

    // 1. A real error during upsert still fails and is NOT cached as unsupported.
    fail_upsert.store(true, Ordering::SeqCst);
    let err = client
        .claim_issue_for_worktree(
            "TEM-41",
            "Todo",
            Some("In Progress"),
            "inst-1",
            "claim-0",
            Duration::ZERO,
        )
        .unwrap_err();
    assert!(err.to_string().contains("rate limit exceeded"), "{err}");
    assert_eq!(upsert_calls.load(Ordering::SeqCst), 1);
    fail_upsert.store(false, Ordering::SeqCst);

    // 2. When the connector reports `supported: false`, claiming proceeds without
    //    creating or reading a claim attachment.
    let first = client
        .claim_issue_for_worktree(
            "TEM-41",
            "Todo",
            Some("In Progress"),
            "inst-1",
            "claim-1",
            Duration::ZERO,
        )
        .unwrap();
    match first {
        ClaimOutcome::Claimed { issue, previous_state_id, claim_attachment_id, .. } => {
            assert_eq!(issue.summary.identifier, "TEM-41");
            assert_eq!(issue.summary.state.name, "In Progress");
            assert_eq!(previous_state_id.as_deref(), Some("st-unstarted"));
            assert_eq!(claim_attachment_id, None);
        }
        other => panic!("expected Claimed, got {other:?}"),
    }
    assert_eq!(upsert_calls.load(Ordering::SeqCst), 2);
    assert_eq!(read_att_calls.load(Ordering::SeqCst), 0);

    // 3. Subsequent claims on a cloned client skip `upsert_claim_attachment` entirely.
    let cloned = client.clone();
    let second = cloned
        .claim_issue_for_worktree(
            "TEM-42",
            "Todo",
            Some("In Progress"),
            "inst-1",
            "claim-2",
            Duration::ZERO,
        )
        .unwrap();
    assert!(matches!(second, ClaimOutcome::Claimed { claim_attachment_id: None, .. }));
    assert_eq!(
        upsert_calls.load(Ordering::SeqCst),
        2,
        "cached unsupported connector must skip upsert_claim_attachment on subsequent claims"
    );
    assert_eq!(read_att_calls.load(Ordering::SeqCst), 0);

    // 4. State update failure when no claim attachment was written rolls back
    //    the state without attempting `delete_attachment`.
    fail_update.store(true, Ordering::SeqCst);
    rollback_called.store(false, Ordering::SeqCst);
    assert!(
        cloned
            .claim_issue_for_worktree(
                "TEM-42",
                "Todo",
                Some("In Progress"),
                "inst-1",
                "claim-3",
                Duration::ZERO,
            )
            .is_err()
    );
    assert!(rollback_called.load(Ordering::SeqCst));
    assert_eq!(delete_calls.load(Ordering::SeqCst), 0);
    fail_update.store(false, Ordering::SeqCst);

    // 5. Reconnecting invalidates the cached capability; if upsert succeeds but
    //    reading attachment metadata reports `supported: false`, the claim still
    //    succeeds (does not falsely yield ClaimedByAnother) and caches unsupported.
    auth.save(Credentials::Claude { mcp_server: None }, Some(matt_account())).unwrap();
    upsert_supported.store(true, Ordering::SeqCst);
    read_supported.store(false, Ordering::SeqCst);
    let third = client
        .claim_issue_for_worktree(
            "TEM-41",
            "Todo",
            Some("In Progress"),
            "inst-1",
            "claim-4",
            Duration::ZERO,
        )
        .unwrap();
    assert!(
        matches!(third, ClaimOutcome::Claimed { claim_attachment_id: Some(ref id), .. } if id == "att-temp-1"),
        "{third:?}"
    );
    assert_eq!(upsert_calls.load(Ordering::SeqCst), 3);
    assert_eq!(read_att_calls.load(Ordering::SeqCst), 1);

    // Cached from the unsupported read: the next claim skips upsert & read.
    let fourth = client
        .claim_issue_for_worktree(
            "TEM-42",
            "Todo",
            Some("In Progress"),
            "inst-1",
            "claim-5",
            Duration::ZERO,
        )
        .unwrap();
    assert!(matches!(fourth, ClaimOutcome::Claimed { claim_attachment_id: None, .. }));
    assert_eq!(upsert_calls.load(Ordering::SeqCst), 3);
    assert_eq!(read_att_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn claude_capability_cache_resists_late_replies_cross_auth_reconnects_and_contradictory_ids() {
    // Shared store backing two distinct Auth handles (simulating two processes or
    // separate Auth instances sharing the channel's credential store).
    let store = Arc::new(MemoryStore::with(Saved {
        credentials: Credentials::Claude { mcp_server: None },
        account: Some(matt_account()),
    }));
    let auth_a = Auth::new(store.clone(), Endpoints::at("http://127.0.0.1:9"));
    let auth_b = Auth::new(store, Endpoints::at("http://127.0.0.1:9"));

    let upsert_calls = Arc::new(AtomicUsize::new(0));
    let upsert_calls_clone = upsert_calls.clone();
    let delete_calls = Arc::new(AtomicUsize::new(0));
    let delete_calls_clone = delete_calls.clone();
    let update_calls = Arc::new(AtomicUsize::new(0));
    let update_calls_clone = update_calls.clone();
    let reconnect_during_upsert = Arc::new(AtomicBool::new(false));
    let reconnect_flag = reconnect_during_upsert.clone();
    let return_contradictory_id = Arc::new(std::sync::Mutex::new(None::<String>));
    let contradictory_id_clone = return_contradictory_id.clone();
    let verified_stray_on_read = Arc::new(AtomicBool::new(false));
    let verified_stray_flag = verified_stray_on_read.clone();
    let upsert_supported = Arc::new(AtomicBool::new(false));
    let upsert_supported_flag = upsert_supported.clone();
    let competing_on_unsupported_read = Arc::new(AtomicBool::new(false));
    let competing_read_flag = competing_on_unsupported_read.clone();
    let auth_for_race = auth_a.clone();

    let runner = Arc::new(ScriptedClaudeRunner::new(move |inv| {
        let prompt = &inv.stdin;
        if prompt.contains("Read-only lookup: fetch the Linear issue") {
            Ok(ScriptedClaudeRunner::structured_ok(json!({
                "ok": true,
                "error": null,
                "found": true,
                "issue": wire_issue_core("TEM-41", "Race and rollback", "Todo", "unstarted"),
                "teamStates": team_states_json(),
                "attachments": []
            })))
        } else if prompt.contains("Create or replace a Linear attachment") {
            upsert_calls_clone.fetch_add(1, Ordering::SeqCst);
            if reconnect_flag.swap(false, Ordering::SeqCst) {
                // Simulate Settings saving a replacement Claude connection with
                // the same `mcp_server = None` while the old upsert is in flight.
                auth_for_race
                    .save(Credentials::Claude { mcp_server: None }, Some(matt_account()))
                    .unwrap();
            }
            if let Some(bad_id) = contradictory_id_clone.lock().unwrap().clone() {
                return Ok(ScriptedClaudeRunner::structured_ok(json!({
                    "ok": true,
                    "error": null,
                    "supported": false,
                    "attachmentId": bad_id
                })));
            }
            if upsert_supported_flag.load(Ordering::SeqCst) {
                Ok(ScriptedClaudeRunner::structured_ok(json!({
                    "ok": true,
                    "error": null,
                    "supported": true,
                    "attachmentId": "att-live"
                })))
            } else {
                Ok(ScriptedClaudeRunner::structured_ok(json!({
                    "ok": true,
                    "error": null,
                    "supported": false,
                    "attachmentId": null
                })))
            }
        } else if prompt.contains("Read-only lookup: list the attachments") {
            if verified_stray_flag.load(Ordering::SeqCst) {
                return Ok(ScriptedClaudeRunner::structured_ok(json!({
                    "ok": true,
                    "error": null,
                    "supported": true,
                    "found": true,
                    "attachments": [{
                        "id": "att-stray",
                        "url": CLAIM_ATTACHMENT_URL,
                        "claimId": null,
                        "instanceId": null
                    }]
                })));
            }
            if competing_read_flag.load(Ordering::SeqCst) {
                return Ok(ScriptedClaudeRunner::structured_ok(json!({
                    "ok": true,
                    "error": null,
                    "supported": false,
                    "found": true,
                    "attachments": [{
                        "id": "att-live",
                        "url": CLAIM_ATTACHMENT_URL,
                        "claimId": "claim-other",
                        "instanceId": "inst-other"
                    }]
                })));
            }
            Ok(ScriptedClaudeRunner::structured_ok(json!({
                "ok": true,
                "error": null,
                "supported": true,
                "found": true,
                "attachments": [{
                    "id": "att-live",
                    "url": CLAIM_ATTACHMENT_URL,
                    "claimId": "claim-live",
                    "instanceId": "inst-1"
                }]
            })))
        } else if prompt.contains("Delete the Linear attachment") {
            assert!(prompt.contains("att-stray"), "{prompt}");
            delete_calls_clone.fetch_add(1, Ordering::SeqCst);
            Ok(ScriptedClaudeRunner::structured_ok(json!({
                "ok": true,
                "error": null
            })))
        } else if prompt.contains("Update the Linear issue identified by `issueId`") {
            update_calls_clone.fetch_add(1, Ordering::SeqCst);
            Ok(ScriptedClaudeRunner::structured_ok(json!({
                "ok": true,
                "error": null,
                "issue": wire_issue_core("TEM-41", "Race and rollback", "In Progress", "started")
            })))
        } else if prompt.contains("Fetch the comments on the Linear issue") {
            Ok(ScriptedClaudeRunner::structured_ok(json!({
                "ok": true,
                "error": null,
                "comments": [],
                "truncated": false
            })))
        } else {
            panic!("unexpected prompt: {prompt}");
        }
    }));

    let client = LinearClient::with_claude_runner(auth_a.clone(), runner);

    // 1. Late reply race (F1): while connection A's upsert is running, Settings
    //    saves connection B (also mcp_server=None). A's late `supported: false`
    //    must fail this in-flight claim without mutating state through B, and
    //    must NOT poison B's cache.
    reconnect_during_upsert.store(true, Ordering::SeqCst);
    let raced_err = client
        .claim_issue_for_worktree(
            "TEM-41",
            "Todo",
            Some("In Progress"),
            "inst-1",
            "claim-old",
            Duration::ZERO,
        )
        .unwrap_err();
    assert!(raced_err.to_string().contains("connection changed"), "{raced_err}");
    assert_eq!(upsert_calls.load(Ordering::SeqCst), 1);
    assert_eq!(update_calls.load(Ordering::SeqCst), 0);

    upsert_supported.store(true, Ordering::SeqCst);
    let live = client
        .claim_issue_for_worktree(
            "TEM-41",
            "Todo",
            Some("In Progress"),
            "inst-1",
            "claim-live",
            Duration::ZERO,
        )
        .unwrap();
    assert!(
        matches!(live, ClaimOutcome::Claimed { claim_attachment_id: Some(ref id), .. } if id == "att-live"),
        "{live:?}"
    );
    assert_eq!(upsert_calls.load(Ordering::SeqCst), 2);

    // 2a. Contradictory reply (F3/F4) with an UNVERIFIED/unrelated attachment ID:
    //     must NOT delete it, must return an error without transitioning state,
    //     and must NOT cache unsupported.
    *return_contradictory_id.lock().unwrap() = Some("att-unrelated-design-doc".into());
    verified_stray_on_read.store(false, Ordering::SeqCst);
    update_calls.store(0, Ordering::SeqCst);
    let unverified_err = client
        .claim_issue_for_worktree(
            "TEM-41",
            "Todo",
            Some("In Progress"),
            "inst-1",
            "claim-bad-unrelated",
            Duration::ZERO,
        )
        .unwrap_err();
    assert!(unverified_err.to_string().contains("att-unrelated-design-doc"), "{unverified_err}");
    assert_eq!(
        delete_calls.load(Ordering::SeqCst),
        0,
        "must never delete an unverified attachment"
    );
    assert_eq!(update_calls.load(Ordering::SeqCst), 0);

    // 2b. Contradictory reply whose attachment ID IS verified as Tempest's claim
    //     attachment on this issue: cleans up the stray attachment, returns an
    //     error without transitioning state, and does NOT cache unsupported.
    *return_contradictory_id.lock().unwrap() = Some("att-stray".into());
    verified_stray_on_read.store(true, Ordering::SeqCst);
    let err = client
        .claim_issue_for_worktree(
            "TEM-41",
            "Todo",
            Some("In Progress"),
            "inst-1",
            "claim-bad",
            Duration::ZERO,
        )
        .unwrap_err();
    assert!(err.to_string().contains("att-stray"), "{err}");
    assert_eq!(delete_calls.load(Ordering::SeqCst), 1);
    assert_eq!(update_calls.load(Ordering::SeqCst), 0);
    *return_contradictory_id.lock().unwrap() = None;
    verified_stray_on_read.store(false, Ordering::SeqCst);

    // Because contradictory replies were not cached, the next claim still runs upsert.
    let after_contradiction = client
        .claim_issue_for_worktree(
            "TEM-41",
            "Todo",
            Some("In Progress"),
            "inst-1",
            "claim-live",
            Duration::ZERO,
        )
        .unwrap();
    assert!(
        matches!(after_contradiction, ClaimOutcome::Claimed { claim_attachment_id: Some(ref id), .. } if id == "att-live")
    );
    assert_eq!(upsert_calls.load(Ordering::SeqCst), 5);

    // 3. Separate Auth handle reconnect (F4): client caches unsupported, then
    //    `auth_b` (another Auth sharing the same store) saves new credentials
    //    with the same `mcp_server=None`. Client must invalidate its cache.
    upsert_supported.store(false, Ordering::SeqCst);
    let _ = client
        .claim_issue_for_worktree(
            "TEM-41",
            "Todo",
            Some("In Progress"),
            "inst-1",
            "claim-u1",
            Duration::ZERO,
        )
        .unwrap();
    assert_eq!(upsert_calls.load(Ordering::SeqCst), 6);

    // Reconnect via the second Auth handle (same mcp_server=None, same account).
    auth_b.save(Credentials::Claude { mcp_server: None }, Some(matt_account())).unwrap();
    upsert_supported.store(true, Ordering::SeqCst);
    let after_external_reconnect = client
        .claim_issue_for_worktree(
            "TEM-41",
            "Todo",
            Some("In Progress"),
            "inst-1",
            "claim-live",
            Duration::ZERO,
        )
        .unwrap();
    assert!(
        matches!(after_external_reconnect, ClaimOutcome::Claimed { claim_attachment_id: Some(ref id), .. } if id == "att-live"),
        "{after_external_reconnect:?}"
    );
    assert_eq!(upsert_calls.load(Ordering::SeqCst), 7);

    // 4. Unsupported read carrying an explicit competing claim (F2): must yield
    //    ClaimedByAnother instead of discarding the competing claim or caching unsupported.
    competing_on_unsupported_read.store(true, Ordering::SeqCst);
    let competing = client
        .claim_issue_for_worktree(
            "TEM-41",
            "Todo",
            Some("In Progress"),
            "inst-1",
            "claim-live",
            Duration::ZERO,
        )
        .unwrap();
    assert!(
        matches!(competing, ClaimOutcome::ClaimedByAnother { winner_instance: Some(ref w) } if w == "inst-other"),
        "{competing:?}"
    );
    competing_on_unsupported_read.store(false, Ordering::SeqCst);
    let after_competing = client
        .claim_issue_for_worktree(
            "TEM-41",
            "Todo",
            Some("In Progress"),
            "inst-1",
            "claim-live",
            Duration::ZERO,
        )
        .unwrap();
    assert!(
        matches!(after_competing, ClaimOutcome::Claimed { claim_attachment_id: Some(ref id), .. } if id == "att-live"),
        "{after_competing:?}"
    );
    assert_eq!(upsert_calls.load(Ordering::SeqCst), 9);
}

#[test]
fn claude_enforces_local_filters_strict_fields_no_mutation_replay_and_secret_redaction() {
    // 1. Flag fallback happens ONLY on non-JSON stderr naming an optional flag.
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = calls.clone();
    let runner = Arc::new(ScriptedClaudeRunner::new(move |inv| {
        let n = calls_clone.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            assert!(inv.command.iter().any(|a| a == "--json-schema"));
            Ok(ClaudeOutput {
                stdout: String::new(),
                stderr: "error: unknown option '--effort'".into(),
                exit_code: Some(1),
                timed_out: false,
            })
        } else {
            assert!(!inv.command.iter().any(|a| a == "--effort"));
            assert!(inv.command.windows(2).any(|w| w == ["--permission-mode", "dontAsk"]));
            assert!(inv.command.iter().any(|a| a == "--disallowedTools"));
            Ok(ClaudeOutput {
                stdout: json!({
                    "type": "result",
                    "subtype": "success",
                    "is_error": false,
                    "result": "```json\n{\"ok\":true,\"error\":null,\"viewer\":{\"id\":\"u1\",\"name\":\"Matt\",\"email\":\"\",\"organizationName\":\"Acme\",\"urlKey\":\"acme\"}}\n```"
                })
                .to_string(),
                stderr: String::new(),
                exit_code: Some(0),
                timed_out: false,
            })
        }
    }));
    let (_auth, client) = claude_client(None, None, runner);
    assert_eq!(client.viewer().unwrap().name, "Matt");
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // 2. A prefixed JSON stdout + stderr flag message MUST NOT retry a mutation!
    let mut_calls = Arc::new(AtomicUsize::new(0));
    let mut_calls_clone = mut_calls.clone();
    let no_retry_runner = Arc::new(ScriptedClaudeRunner::new(move |_| {
        mut_calls_clone.fetch_add(1, Ordering::SeqCst);
        Ok(ClaudeOutput {
            stdout: "notice\n{\"ok\":true,\"attachmentId\":\"att-1\"}".into(),
            stderr: "post-run helper: unknown option --effort".into(),
            exit_code: Some(1),
            timed_out: false,
        })
    }));
    let (_auth, no_retry_client) = claude_client(None, None, no_retry_runner);
    assert!(no_retry_client.update_issue_state("TEM-39", "st-started").is_err());
    assert_eq!(
        mut_calls.load(Ordering::SeqCst),
        1,
        "must never replay a mutation when stdout is non-empty"
    );

    // 3. Auth error on stderr redacts secrets BEFORE truncation (even across the 300-char cut)
    //    and redacts arbitrary Keychain secrets regardless of variable name.
    let mut secret_env = BTreeMap::new();
    secret_env.insert("CLAUDE_CODE_OAUTH_TOKEN".into(), "super-secret-oauth-token".into());
    let long_stderr = format!(
        "{}super-secret-oauth-token{}custom-keychain-secret",
        "x".repeat(294),
        "y".repeat(400)
    );
    let leak_runner = Arc::new(
        ScriptedClaudeRunner::new(move |_| {
            Ok(ClaudeOutput {
                stdout: String::new(),
                stderr: long_stderr.clone(),
                exit_code: Some(1),
                timed_out: false,
            })
        })
        .with_env(secret_env.clone())
        .with_secrets(vec!["custom-keychain-secret".into()]),
    );
    let (_auth, leak_client) = claude_client(None, None, leak_runner);
    let leak_err = leak_client.viewer().unwrap_err().to_string();
    assert!(!leak_err.contains("super-secret"), "{leak_err}");
    assert!(!leak_err.contains("custom-keychain-secret"), "{leak_err}");
    assert!(leak_err.contains("[REDACTED]"), "{leak_err}");

    // 3b. Secret echoed in viewer.name or a mismatched issue identifier is also redacted.
    let echo_runner = Arc::new(
        ScriptedClaudeRunner::new(|inv| {
            if inv.stdin.contains("currently authenticated Linear user") {
                Ok(ScriptedClaudeRunner::structured_ok(json!({
                    "ok": true,
                    "error": null,
                    "viewer": {
                        "id": "u-1",
                        "name": "super-secret-oauth-token",
                        "email": "",
                        "organizationName": "Acme",
                        "urlKey": "acme"
                    }
                })))
            } else {
                let mut core =
                    wire_issue_core("super-secret-oauth-token", "T", "Todo", "unstarted");
                core["summary"]["id"] = json!("other-id");
                Ok(ScriptedClaudeRunner::structured_ok(json!({
                    "ok": true,
                    "error": null,
                    "found": true,
                    "issue": core
                })))
            }
        })
        .with_env(secret_env),
    );
    let (_auth, echo_client) = claude_client(None, None, echo_runner);
    let viewer_echo_err = echo_client.viewer().unwrap_err().to_string();
    assert!(!viewer_echo_err.contains("super-secret-oauth-token"), "{viewer_echo_err}");
    let id_echo_err = echo_client.issue("TEM-39").unwrap_err().to_string();
    assert!(!id_echo_err.contains("super-secret-oauth-token"), "{id_echo_err}");
    assert!(id_echo_err.contains("[REDACTED]"), "{id_echo_err}");

    // 4. Incomplete {"ok": true} without required `found` field returns a parse error, NOT Ok(None).
    let incomplete_runner = Arc::new(ScriptedClaudeRunner::new(|_| {
        Ok(ScriptedClaudeRunner::structured_ok(json!({ "ok": true })))
    }));
    let (_auth, incomplete_client) = claude_client(None, None, incomplete_runner);
    assert!(incomplete_client.issue("TEM-39").is_err());

    // 5. Permission denial inside structured ok:false reply suggests exact server name (including `__`).
    let denied_runner = Arc::new(ScriptedClaudeRunner::new(|_| {
        Ok(ClaudeOutput {
            stdout: json!({
                "type": "result",
                "subtype": "success",
                "is_error": false,
                "result": "",
                "structured_output": {
                    "ok": false,
                    "error": "No Linear tools allowed.",
                    "viewer": null
                },
                "permission_denials": [
                    { "tool_name": "mcp__corp__linear__get_user" }
                ]
            })
            .to_string(),
            stderr: String::new(),
            exit_code: Some(0),
            timed_out: false,
        })
    }));
    let (_auth, denied_client) = claude_client(None, None, denied_runner);
    let err = denied_client.viewer().unwrap_err().to_string();
    assert!(err.contains("\"corp__linear\""), "{err}");
    assert!(err.contains("Settings → Linear"), "{err}");

    // 6. Local search filters enforce ownership by Linear user ID (distinguishing
    //    duplicate display names and surviving user renames), empty state fields,
    //    labels, and exact integer priority.
    let filter_runner = Arc::new(ScriptedClaudeRunner::new(|_| {
        Ok(ScriptedClaudeRunner::structured_ok(json!({
            "ok": true,
            "error": null,
            "viewerId": "user-1",
            "issues": [
                {
                    "id": "u1",
                    "identifier": "TEM-1",
                    "number": 1,
                    "title": "Different user sharing the same display name",
                    "url": "https://linear.app/acme/issue/TEM-1/x",
                    "updatedAt": "2026-12-08T00:00:00Z",
                    "priority": 2,
                    "state": { "id": "s1", "name": "In Progress", "type": "started" },
                    "team": { "id": "t1", "key": "TEM", "name": "Tempest" },
                    "assigneeId": "user-2",
                    "assigneeName": "Matt",
                    "creatorId": "user-2",
                    "creatorName": "Matt",
                    "labels": ["auto"]
                },
                {
                    "id": "u2",
                    "identifier": "TEM-2",
                    "number": 2,
                    "title": "Empty state and fractional priority",
                    "url": "https://linear.app/acme/issue/TEM-2/x",
                    "updatedAt": "2026-12-08T00:00:00Z",
                    "priority": 1.6,
                    "state": { "id": "", "name": "", "type": "" },
                    "team": { "id": "t1", "key": "TEM", "name": "Tempest" },
                    "assigneeId": "user-1",
                    "assigneeName": "Matt",
                    "creatorId": "user-1",
                    "creatorName": "Matt",
                    "labels": ["auto"]
                },
                {
                    "id": "u3",
                    "identifier": "TEM-3",
                    "number": 3,
                    "title": "Unlabeled",
                    "url": "https://linear.app/acme/issue/TEM-3/x",
                    "updatedAt": "2026-12-08T00:00:00Z",
                    "priority": 2,
                    "state": { "id": "s1", "name": "In Progress", "type": "started" },
                    "team": { "id": "t1", "key": "TEM", "name": "Tempest" },
                    "assigneeId": "user-1",
                    "assigneeName": "Matt",
                    "creatorId": "user-1",
                    "creatorName": "Matt",
                    "labels": []
                },
                {
                    "id": "u4",
                    "identifier": "TEM-4",
                    "number": 4,
                    "title": "Exact match (even after user rename)",
                    "url": "https://linear.app/acme/issue/TEM-4/x",
                    "updatedAt": "2026-12-08T00:00:00Z",
                    "priority": 2,
                    "state": { "id": "s1", "name": "In Progress", "type": "started" },
                    "team": { "id": "t1", "key": "TEM", "name": "Tempest" },
                    "assigneeId": "user-1",
                    "assigneeName": "Matthew Flower (Renamed)",
                    "creatorId": "user-9",
                    "creatorName": "Alice",
                    "labels": ["auto"]
                }
            ],
            "nextCursor": null
        })))
    }));
    let (_auth, filter_client) = claude_client(None, Some(matt_account()), filter_runner);
    let page = filter_client
        .search_issues(
            &IssueQuery {
                mine: Mine::Assigned,
                state_types: vec!["started".into()],
                state_names: vec!["In Progress".into()],
                label_names: vec!["auto".into()],
                priorities: vec![2],
                ..Default::default()
            },
            50,
            None,
        )
        .unwrap();
    assert_eq!(page.nodes.len(), 1);
    assert_eq!(page.nodes[0].identifier, "TEM-4");
}

#[cfg(unix)]
#[test]
fn process_claude_runner_executes_stand_in_script_and_strips_nested_env() {
    use std::os::unix::fs::PermissionsExt;

    let unique = format!(
        "tempest-claude-mule-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    );
    let dir = std::env::temp_dir().join(unique);
    std::fs::create_dir_all(&dir).unwrap();
    let script_path = dir.join("fake-claude");
    let script = r#"#!/bin/sh
if [ -n "$CLAUDECODE" ] || [ -n "$CLAUDE_CODE_ENTRYPOINT" ]; then
  echo "nested env not stripped" >&2
  exit 2
fi
cat >/dev/null
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"","structured_output":{"ok":true,"error":null,"viewer":{"id":"u-9","name":"Script User","email":"s@example.com","organizationName":"StandInOrg","urlKey":"standin"}}}'
"#;
    std::fs::write(&script_path, script).unwrap();
    std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();

    let paths = Paths::new(dir.join("config"));
    let config = AppConfig {
        claude_path: Some(script_path.to_string_lossy().into_owned()),
        ..Default::default()
    };
    let runner = Arc::new(ProcessClaudeRunner::with_resolver(
        paths,
        PathResolver::with_search_path("/usr/bin:/bin"),
        config,
    ));
    let store = MemoryStore::with(Saved {
        credentials: Credentials::Claude { mcp_server: None },
        account: None,
    });
    let auth = Auth::new(Arc::new(store), Endpoints::at("http://127.0.0.1:9"));
    let client = LinearClient::with_claude_runner(auth, runner);

    let viewer = client.viewer().unwrap();
    assert_eq!(viewer.name, "Script User");
    assert_eq!(viewer.organization.name, "StandInOrg");
    assert_eq!(viewer.organization.url_key, "standin");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_secret_claude_prints_broken_up_is_not_shown() {
    let said = |stderr: &str| {
        let stderr = stderr.to_owned();
        let runner = ScriptedClaudeRunner::new(move |_| {
            Ok(ClaudeOutput {
                stdout: String::new(),
                stderr: stderr.clone(),
                exit_code: Some(1),
                timed_out: false,
            })
        })
        .with_env([("CLAUDE_CODE_OAUTH_TOKEN".into(), "sk-ant-oat-example".into())].into())
        .with_secrets(vec!["-----BEGIN KEY-----\nabcd\nefgh\n-----END KEY-----".into()]);
        let (_auth, client) = claude_client(None, None, Arc::new(runner));
        let error = client.viewer().unwrap_err().to_string();
        error.strip_prefix("Linear: Claude Code exited with code 1: ").unwrap().to_owned()
    };

    // A color code in a token from the environment.
    assert_eq!(said("401 for sk-ant-\x1b[0moat-example"), "401 for [REDACTED]");
    // A header on two lines, with a token Tempest does not know.
    assert_eq!(
        said("Authorization: Bearer\n  other-token-123\nrejected"),
        "Authorization: Bearer\n  [REDACTED]\nrejected"
    );
    // A Keychain secret of several lines, with other line endings.
    assert_eq!(
        said("bad key: -----BEGIN KEY-----\r\nabcd\r\nefgh\r\n-----END KEY-----\r\nnot found"),
        "bad key: [REDACTED]\r\nnot found"
    );
}

/// A connector may leave out the ID of the status an issue has, or give the
/// one to move it to. Either way there is no earlier status to go back to, but
/// only the first has been moved.
#[test]
fn a_claim_says_whether_it_moved_an_issue_it_cannot_move_back() {
    for (state_id, is_moved) in [("", true), ("st-started", false)] {
        let updates = Arc::new(AtomicUsize::new(0));
        let updates_seen = updates.clone();
        let runner = Arc::new(ScriptedClaudeRunner::new(move |inv| {
            let prompt = &inv.stdin;
            let mut reply = json!({ "ok": true, "error": null });
            if prompt.contains("Read-only lookup: fetch the Linear issue") {
                reply["found"] = json!(true);
                reply["issue"] = wire_issue_core("TEM-43", "Task", "Todo", "unstarted");
                reply["issue"]["summary"]["state"]["id"] = json!(state_id);
                reply["teamStates"] = team_states_json();
                reply["attachments"] = json!([]);
            } else if prompt.contains("Create or replace a Linear attachment") {
                reply["supported"] = json!(false);
                reply["attachmentId"] = json!(null);
            } else if prompt.contains("Update the Linear issue identified by `issueId`") {
                updates_seen.fetch_add(1, Ordering::SeqCst);
                reply["issue"] = wire_issue_core("TEM-43", "Task", "In Progress", "started");
            } else if prompt.contains("Fetch the comments on the Linear issue") {
                reply["comments"] = json!([]);
                reply["truncated"] = json!(false);
            } else {
                panic!("unexpected prompt: {prompt}");
            }
            Ok(ScriptedClaudeRunner::structured_ok(reply))
        }));
        let (_auth, client) = claude_client(None, Some(matt_account()), runner);
        let target = Some("In Progress");
        let claimed = client
            .claim_issue_for_worktree("TEM-43", "Todo", target, "mac", "c-1", Duration::ZERO)
            .unwrap();
        let ClaimOutcome::Claimed { moved, previous_state_id, .. } = claimed else {
            panic!("expected Claimed, got {claimed:?}");
        };
        assert_eq!((moved, previous_state_id), (is_moved, None), "{state_id:?}");
        assert_eq!(updates.load(Ordering::SeqCst), usize::from(is_moved), "{state_id:?}");
    }
}
