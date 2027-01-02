//! Signing in, keeping the sign-in fresh, and asking about issues, against
//! the stand-in Linear.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use tempest_core::config::{IssueTracker, LinearRepoConfig, LinearTicketScope};
use tempest_core::issue::{IssueProvider, IssueSource};
use tempest_linear::credentials::{CredentialStore, MemoryStore, Saved};
use tempest_linear::fake::{FakeLinear, browser_get, comment_json, issue_json};
use tempest_linear::oauth::{CLIENT_ID, SignIn, exchange_code, redirect_uri, refresh};
use tempest_linear::{
    Auth, ClaimOutcome, Connection, Credentials, Error, LinearClient, LinearIssueProvider,
    StateTransition,
};

fn signed_in(fake: &FakeLinear) -> (Auth, Credentials) {
    let sign_in = SignIn::start_with(&fake.endpoints, CLIENT_ID, 0).unwrap();
    let url = sign_in.url.clone();
    let (page, credentials) = std::thread::scope(|scope| {
        let page = scope.spawn(|| fake.approve(&url));
        let credentials = sign_in.finish(Duration::from_secs(10), &|| false).unwrap();
        (page.join().unwrap(), credentials)
    });
    assert!(page.contains("Tempest is connected to Linear"), "{page}");
    let auth = Auth::new(Arc::new(MemoryStore::default()), fake.endpoints.clone());
    (auth, credentials)
}

#[test]
fn connect_with_linear_then_fetch_and_list_issues() {
    let fake = FakeLinear::start();
    fake.add_issue(issue_json(
        "TEM-9",
        "New session from Linear Ticket",
        "Add an option.",
        "matt/tem-9-new-session",
    ));
    let (auth, credentials) = signed_in(&fake);
    let Credentials::OAuth { access_token, scope, .. } = &credentials else {
        panic!("expected OAuth credentials, got {credentials:?}");
    };
    assert_eq!(access_token, &fake.access_token());
    assert_eq!(scope, "read,write");
    assert!(credentials.has_write_scope());

    let client = LinearClient::new(auth.clone());
    let viewer = client.viewer_for(&credentials).unwrap();
    auth.save(credentials, Some(viewer.account())).unwrap();
    match auth.connection().unwrap() {
        Connection::OAuth(Some(account)) => assert_eq!(account.organization, "Acme"),
        other => panic!("{other:?}"),
    }

    let provider = LinearIssueProvider::new(client);
    let listed = provider.list_open_issues(Path::new("/")).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].label(), "TEM-9");
    let reference = tempest_core::issue::linear::parse_linear_target("tem-9").unwrap();
    let detail = provider.fetch_issue(Path::new("/"), &reference).unwrap();
    assert_eq!(detail.source, IssueSource::Linear);
    assert_eq!(detail.body, "Add an option.");
    assert_eq!(detail.branch_name(), "matt/tem-9-new-session");
    // A link to another workspace's TEM-9 is not taken for this one's.
    let elsewhere = tempest_core::issue::linear::parse_linear_target(
        "https://linear.app/personal/issue/TEM-9/x",
    )
    .unwrap();
    let error = provider.fetch_issue(Path::new("/"), &elsewhere).unwrap_err();
    assert!(error.contains("personal workspace"), "{error}");
    let here =
        tempest_core::issue::linear::parse_linear_target("https://linear.app/acme/issue/TEM-9/x")
            .unwrap();
    assert!(provider.fetch_issue(Path::new("/"), &here).is_ok());
    let missing = tempest_core::issue::linear::parse_linear_target("TEM-404").unwrap();
    assert_eq!(
        provider.fetch_issue(Path::new("/"), &missing).unwrap_err(),
        "No Linear issue TEM-404 found."
    );

    // The search sent Linear's filter for open issues of mine.
    let search = fake.requests().into_iter().find(|r| r.body.contains("issues(")).unwrap();
    assert!(search.body.contains("isMe"), "{}", search.body);
    assert_eq!(
        search.authorization.as_deref(),
        Some(format!("Bearer {}", fake.access_token()).as_str())
    );
}

#[test]
fn tokens_about_to_run_out_are_refreshed_once_across_threads() {
    let fake = FakeLinear::start();
    fake.add_issue(issue_json("TEM-1", "One", "", ""));
    fake.set_expires_in(10); // inside the refresh margin
    let (auth, credentials) = signed_in(&fake);
    auth.save(credentials, None).unwrap();
    fake.set_expires_in(86_399);

    // Several requests at once: one refresh, and every one gets through
    // (a second refresh with the rotated-away token would fail).
    std::thread::scope(|scope| {
        for _ in 0..4 {
            let client = LinearClient::new(auth.clone());
            scope.spawn(move || client.issue("TEM-1").unwrap().expect("issue"));
        }
    });
    assert_eq!(fake.refreshes(), 1);

    // A token Linear stops taking early is refreshed on refusal.
    fake.expire_access_token();
    let client = LinearClient::new(auth.clone());
    assert!(client.issue("TEM-1").unwrap().is_some());
    assert_eq!(fake.refreshes(), 2);

    // If Linear cannot be told, disconnecting keeps the sign-in and says so.
    fake.fail_revocations(true);
    let error = auth.disconnect().unwrap_err();
    assert!(matches!(error, Error::NotRevoked(_)), "{error:?}");
    assert!(error.to_string().starts_with("Tempest is still connected"), "{error}");
    assert!(matches!(auth.connection().unwrap(), Connection::OAuth(_)));
    fake.fail_revocations(false);

    // Disconnecting revokes and forgets.
    let refresh_token = fake.refresh_token();
    auth.disconnect().unwrap();
    assert_eq!(fake.revoked(), [refresh_token]);
    assert_eq!(auth.connection().unwrap(), Connection::NotConnected);
    assert_eq!(client.issue("TEM-1").unwrap_err(), Error::NotConnected(IssueTracker::Linear));
}

#[test]
fn personal_api_keys_are_sent_as_they_are_and_refusals_say_so() {
    let fake = FakeLinear::start();
    fake.accept_api_key("lin_api_good");
    let auth = Auth::new(Arc::new(MemoryStore::default()), fake.endpoints.clone());
    let client = LinearClient::new(auth.clone());

    let good = Credentials::ApiKey { key: "lin_api_good".into() };
    assert_eq!(client.viewer_for(&good).unwrap().name, "Matt");
    let bad = Credentials::ApiKey { key: "lin_api_bad".into() };
    assert!(matches!(client.viewer_for(&bad), Err(Error::SignInExpired(..))));

    auth.save(good, None).unwrap();
    assert!(matches!(auth.connection().unwrap(), Connection::ApiKey(None)));
    assert_eq!(client.viewer().unwrap().organization.url_key, "acme");
    let sent = fake.requests().last().unwrap().authorization.clone();
    assert_eq!(sent.as_deref(), Some("lin_api_good"));
}

#[test]
fn the_loopback_ignores_strangers_and_reports_a_refusal() {
    let fake = FakeLinear::start();
    let sign_in = SignIn::start_with(&fake.endpoints, CLIENT_ID, 0).unwrap();
    let query = sign_in.url.split_once('?').unwrap().1.to_owned();
    let params: std::collections::HashMap<String, String> =
        form_urlencoded::parse(query.as_bytes()).into_owned().collect();
    let (redirect, state) = (params["redirect_uri"].clone(), params["state"].clone());
    std::thread::scope(|scope| {
        let browser = scope.spawn(|| {
            let favicon = browser_get(&redirect.replace("/oauth/linear/callback", "/favicon.ico"));
            let stranger = browser_get(&format!("{redirect}?code=x&state=wrong"));
            let declined = browser_get(&format!("{redirect}?error=access_denied&state={state}"));
            (favicon, stranger, declined)
        });
        let outcome = sign_in.finish(Duration::from_secs(10), &|| false);
        let (favicon, stranger, declined) = browser.join().unwrap();
        assert!(favicon.starts_with("HTTP/1.1 404"), "{favicon}");
        assert!(stranger.starts_with("HTTP/1.1 400"), "{stranger}");
        assert!(declined.contains("was not connected"), "{declined}");
        assert_eq!(
            outcome.unwrap_err(),
            Error::SignIn("Connecting to Linear was declined.".into())
        );
    });

    // Cancelling stops the wait.
    let sign_in = SignIn::start_with(&fake.endpoints, CLIENT_ID, 0).unwrap();
    let error = sign_in.finish(Duration::from_secs(10), &|| true).unwrap_err();
    assert_eq!(error, Error::SignIn("Connecting to Linear was cancelled.".into()));
}

#[test]
fn the_picker_list_follows_pages() {
    let fake = FakeLinear::start();
    fake.accept_api_key("k");
    for n in 1..=130 {
        fake.add_issue(issue_json(&format!("TEM-{n}"), &format!("Issue {n}"), "", ""));
    }
    let auth = Auth::new(Arc::new(MemoryStore::default()), fake.endpoints.clone());
    auth.save(Credentials::ApiKey { key: "k".into() }, None).unwrap();
    let provider = LinearIssueProvider::new(LinearClient::new(auth));
    let listed = provider.list_open_issues(Path::new("/")).unwrap();
    assert_eq!(listed.len(), 130, "both pages");
    assert!(listed.iter().any(|issue| issue.label() == "TEM-130"));
}

#[test]
fn the_browser_hears_connected_only_once_the_sign_in_is_kept() {
    let fake = FakeLinear::start();
    let sign_in = SignIn::start_with(&fake.endpoints, CLIENT_ID, 0).unwrap();
    let url = sign_in.url.clone();
    let (page, outcome) = std::thread::scope(|scope| {
        let page = scope.spawn(|| fake.approve(&url));
        let outcome = sign_in.finish_with(Duration::from_secs(10), &|| false, |_| {
            Err::<(), _>(Error::Store(IssueTracker::Linear, "the Keychain is locked".into()))
        });
        (page.join().unwrap(), outcome)
    });
    assert!(outcome.is_err());
    assert!(page.contains("could not finish connecting"), "{page}");
    assert!(!page.contains("Tempest is connected"), "{page}");
}

#[test]
fn replacing_a_sign_in_revokes_the_one_before() {
    let fake = FakeLinear::start();
    let (auth, credentials) = signed_in(&fake);
    auth.save(credentials, None).unwrap();
    let refresh_token = fake.refresh_token();

    // If Linear cannot be told, the sign-in stays as it was and the error
    // says so.
    fake.fail_revocations(true);
    let error = auth.save(Credentials::ApiKey { key: "lin_api_new".into() }, None).unwrap_err();
    assert!(matches!(error, Error::NotReplaced(_)), "{error:?}");
    assert!(error.to_string().starts_with("Tempest kept its current Linear sign-in"), "{error}");
    assert!(matches!(auth.connection().unwrap(), Connection::OAuth(_)));
    fake.fail_revocations(false);

    auth.save(Credentials::ApiKey { key: "lin_api_new".into() }, None).unwrap();
    assert_eq!(fake.revoked(), [refresh_token]);
    assert!(matches!(auth.connection().unwrap(), Connection::ApiKey(None)));

    // Switching from OAuth to Claude mode also revokes the old OAuth token first.
    let (_, oauth_again) = signed_in(&fake);
    auth.save(oauth_again, None).unwrap();
    let second_refresh = fake.refresh_token();
    auth.save(Credentials::Claude { mcp_server: None }, None).unwrap();
    assert_eq!(fake.revoked().last().map(String::as_str), Some(second_refresh.as_str()));
    assert!(matches!(auth.connection().unwrap(), Connection::Claude(None)));
}

#[test]
fn lists_teams_finds_available_tickets_and_transitions_states() {
    let fake = FakeLinear::start();
    fake.accept_api_key("lin_api_key");
    let mut low = issue_json("TEM-10", "Low priority", "desc", "me/tem-10");
    low["priority"] = serde_json::json!(4);
    let mut urgent = issue_json("TEM-12", "Urgent bug", "desc", "me/tem-12");
    urgent["priority"] = serde_json::json!(1);
    let mut in_progress = issue_json("TEM-11", "Already started", "desc", "me/tem-11");
    in_progress["state"] = serde_json::json!({ "id": "state-tem-in-progress", "name": "In Progress", "type": "started" });
    let mut other_team = issue_json("OPS-1", "Other team", "desc", "me/ops-1");
    other_team["priority"] = serde_json::json!(1);
    let mut unassigned = issue_json("TEM-13", "Unassigned medium", "desc", "me/tem-13");
    unassigned["priority"] = serde_json::json!(3);
    unassigned["assignee"] = serde_json::Value::Null;
    let mut teammate = issue_json("TEM-14", "Teammate ticket", "desc", "me/tem-14");
    teammate["priority"] = serde_json::json!(2);
    teammate["assignee"] = serde_json::json!({ "name": "Alice" });

    for issue in [low, urgent, in_progress, other_team, unassigned, teammate] {
        fake.add_issue(issue);
    }

    let auth = Auth::new(Arc::new(MemoryStore::default()), fake.endpoints.clone());
    auth.save(Credentials::ApiKey { key: "lin_api_key".into() }, None).unwrap();
    let client = LinearClient::new(auth);

    let teams = client.list_teams().unwrap();
    let team_keys: Vec<&str> = teams.iter().map(|t| t.key.as_str()).collect();
    assert_eq!(team_keys, ["OPS", "TEM"]);
    let tem_states: Vec<&str> =
        teams[1].sorted_states().into_iter().map(|s| s.name.as_str()).collect();
    assert_eq!(tem_states, ["Backlog", "Todo", "In Progress", "In Review", "Done", "Canceled"]);

    // Filter by team + default "Todo" available status + priority ordering.
    let cfg = LinearRepoConfig {
        auto_pickup: Some(true),
        team_key: Some("TEM".into()),
        ..Default::default()
    };
    let available = client.find_available_issues(&cfg).unwrap();
    let ids: Vec<&str> = available.iter().map(|i| i.identifier.as_str()).collect();
    assert_eq!(ids, ["TEM-12", "TEM-14", "TEM-13", "TEM-10"]);

    // UnassignedOrMine excludes Alice's ticket.
    let mine_cfg = LinearRepoConfig { scope: Some(LinearTicketScope::UnassignedOrMine), ..cfg };
    let mine_ids: Vec<String> = client
        .find_available_issues(&mine_cfg)
        .unwrap()
        .into_iter()
        .map(|i| i.identifier)
        .collect();
    assert_eq!(mine_ids, ["TEM-12", "TEM-13", "TEM-10"]);

    // Claiming transitions Todo -> In Progress, attaches the claim marker, and
    // returns previous state ID.
    let claimed = client
        .claim_issue_for_worktree(
            "TEM-12",
            "Todo",
            Some("In Progress"),
            "inst-a",
            "claim-1",
            Duration::ZERO,
        )
        .unwrap();
    match claimed {
        ClaimOutcome::Claimed {
            issue,
            moved,
            previous_state_id,
            claim_attachment_id,
            comments_warning,
        } => {
            assert_eq!(issue.summary.state.name, "In Progress");
            assert!(moved);
            assert_eq!(previous_state_id.as_deref(), Some("state-tem-todo"));
            assert!(claim_attachment_id.is_some());
            assert!(comments_warning.is_none());
        }
        other => panic!("expected Claimed, got {other:?}"),
    }
    assert_eq!(fake.issue_state("TEM-12").as_deref(), Some("In Progress"));
    assert_eq!(fake.attachment_claim_id("TEM-12").as_deref(), Some("claim-1"));

    // One that already has the status it is to get is claimed where it is.
    for target in [None, Some("Todo")] {
        let kept = client
            .claim_issue_for_worktree("TEM-13", "Todo", target, "inst-a", "c", Duration::ZERO)
            .unwrap();
        assert!(
            matches!(kept, ClaimOutcome::Claimed { moved: false, previous_state_id: None, .. }),
            "{target:?}: {kept:?}"
        );
    }

    // Claiming the same ticket again reports NoLongerAvailable.
    let second = client
        .claim_issue_for_worktree(
            "TEM-12",
            "Todo",
            Some("In Progress"),
            "inst-b",
            "claim-2",
            Duration::ZERO,
        )
        .unwrap();
    assert!(matches!(
        second,
        ClaimOutcome::NoLongerAvailable { current_state } if current_state == "In Progress"
    ));

    // If a competing instance overwrites the claim marker during the verify window,
    // claim_issue_for_worktree yields with ClaimedByAnother.
    fake.set_competing_claim("TEM-13", "inst-winner", "claim-winner");
    let lost = client
        .claim_issue_for_worktree(
            "TEM-13",
            "Todo",
            Some("In Progress"),
            "inst-loser",
            "claim-loser",
            Duration::ZERO,
        )
        .unwrap();
    assert!(matches!(
        lost,
        ClaimOutcome::ClaimedByAnother { winner_instance: Some(ref w) } if w == "inst-winner"
    ));

    // Moving to Done via update_issue_state_to_done transitions In Progress -> Done
    // and cleans up the Tempest claim attachment.
    let done = client.update_issue_state_to_done("TEM-12", Some("acme"), "Done").unwrap();
    assert!(done.cleanup_warning.is_none());
    assert!(matches!(
        done.transition,
        StateTransition::Moved { ref previous_state, ref issue }
            if previous_state == "In Progress" && issue.summary.state.name == "Done"
    ));
    assert_eq!(fake.issue_state("TEM-12").as_deref(), Some("Done"));
    assert_eq!(fake.attachment_claim_id("TEM-12"), None, "claim attachment cleaned up on done");

    // Repeating on a completed or canceled issue skips overwriting it (F17).
    let repeat_done = client.update_issue_state_to_done("TEM-12", Some("acme"), "Done").unwrap();
    assert!(matches!(repeat_done.transition, StateTransition::SkippedTerminal { .. }));
    fake.set_issue_state("TEM-10", "Canceled");
    let canceled = client.update_issue_state_to_done("TEM-10", Some("acme"), "Done").unwrap();
    assert!(matches!(canceled.transition, StateTransition::SkippedTerminal { .. }));
    assert_eq!(fake.issue_state("TEM-10").as_deref(), Some("Canceled"));

    // Cross-workspace guard refuses to touch a ticket whose stored URL belongs
    // to a different Linear workspace than the currently connected one (F2).
    let wrong_ws =
        client.update_issue_state_to_done("TEM-14", Some("other-workspace"), "Done").unwrap_err();
    assert!(wrong_ws.to_string().contains("other-workspace"), "{wrong_ws}");
    assert_eq!(fake.issue_state("TEM-14").as_deref(), Some("Todo"));

    // Unknown status reports available statuses clearly.
    let err = client.update_issue_state_by_name("TEM-12", "Shipped").unwrap_err();
    assert!(err.to_string().contains("no status named \"Shipped\""), "{err}");
    assert!(err.to_string().contains("Done"), "{err}");
}

#[test]
fn claim_verify_error_rolls_back_done_surfaces_cleanup_warning_and_unicode_status_matches() {
    let fake = FakeLinear::start();
    fake.accept_api_key("k");
    fake.set_team_states(
        "UNI",
        vec![
            serde_json::json!({ "id": "s-uni-avail", "name": "À faire", "type": "unstarted", "position": 0.0 }),
            serde_json::json!({ "id": "s-uni-prog", "name": "En cours", "type": "started", "position": 1.0 }),
            serde_json::json!({ "id": "s-uni-done", "name": "Terminé", "type": "completed", "position": 2.0 }),
        ],
    );
    let mut uni_issue = issue_json("UNI-1", "Unicode status", "desc", "me/uni-1");
    uni_issue["state"] =
        serde_json::json!({ "id": "s-uni-avail", "name": "À faire", "type": "unstarted" });
    fake.add_issue(uni_issue);
    let auth = Auth::new(Arc::new(MemoryStore::default()), fake.endpoints.clone());
    auth.save(Credentials::ApiKey { key: "k".into() }, None).unwrap();
    let client = LinearClient::new(auth);

    // F11: Non-ASCII case folding ("à faire" matches "À faire").
    let cfg = LinearRepoConfig {
        auto_pickup: Some(true),
        team_key: Some("UNI".into()),
        available_status: Some("à faire".into()),
        in_progress_status: Some("en cours".into()),
        done_status: Some("terminé".into()),
        ..Default::default()
    };
    let found = client.find_available_issues(&cfg).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].identifier, "UNI-1");

    // F1: Verification read failure rolls back both status and claim attachment.
    fake.set_attachment_read_error(Some("verify read timeout"));
    let err = client
        .claim_issue_for_worktree(
            "UNI-1",
            "à faire",
            Some("en cours"),
            "inst-1",
            "claim-1",
            Duration::ZERO,
        )
        .unwrap_err();
    assert!(err.to_string().contains("verify read timeout"), "{err}");
    assert_eq!(fake.issue_state("UNI-1").as_deref(), Some("À faire"), "state rolled back");
    assert_eq!(fake.attachment_claim_id("UNI-1"), None, "claim attachment rolled back");
    fake.set_attachment_read_error(None);

    // Claim succeeds once verification read works, then Done surfaces cleanup warning if
    // deleting the claim attachment fails (F10).
    let claimed = client
        .claim_issue_for_worktree(
            "UNI-1",
            "à faire",
            Some("en cours"),
            "inst-1",
            "claim-2",
            Duration::ZERO,
        )
        .unwrap();
    assert!(matches!(claimed, ClaimOutcome::Claimed { .. }));
    fake.set_attachment_delete_error(Some("delete timed out"));
    let done = client.update_issue_state_to_done("UNI-1", Some("acme"), "terminé").unwrap();
    assert!(matches!(done.transition, StateTransition::Moved { .. }));
    assert!(
        done.cleanup_warning.as_deref().is_some_and(|w| w.contains("delete timed out")),
        "expected cleanup warning, got {:?}",
        done.cleanup_warning
    );
}

#[test]
fn read_only_oauth_token_reports_reconnect_guidance_on_write() {
    let fake = FakeLinear::start();
    fake.set_oauth_scope("read");
    fake.add_issue(issue_json("TEM-9", "Ticket", "", "me/tem-9"));
    let (auth, credentials) = signed_in(&fake);
    assert!(!credentials.has_write_scope());
    auth.save(credentials, None).unwrap();
    assert!(!auth.has_write_scope().unwrap());

    let client = LinearClient::new(auth);
    let err = client.update_issue_state_by_name("TEM-9", "In Progress").unwrap_err();
    assert!(err.to_string().contains("Settings → Linear"), "{err}");
    assert_eq!(fake.issue_state("TEM-9").as_deref(), Some("Todo"));
}

#[test]
fn available_query_is_case_insensitive_pages_past_300_and_teams_query_is_flat() {
    let fake = FakeLinear::start();
    fake.accept_api_key("k");
    for n in 1..=305 {
        let mut issue = issue_json(&format!("TEM-{n}"), &format!("Ticket {n}"), "", "");
        issue["priority"] = serde_json::json!(if n == 305 { 1 } else { 4 });
        fake.add_issue(issue);
    }
    let auth = Auth::new(Arc::new(MemoryStore::default()), fake.endpoints.clone());
    auth.save(Credentials::ApiKey { key: "k".into() }, None).unwrap();
    let client = LinearClient::new(auth);

    // Lowercase available_status matches "Todo" via eqIgnoreCase and reads page 4.
    let cfg = LinearRepoConfig {
        auto_pickup: Some(true),
        available_status: Some("todo".into()),
        team_key: Some("TEM".into()),
        ..Default::default()
    };
    let available = client.find_available_issues(&cfg).unwrap();
    assert_eq!(available.len(), 305);
    assert_eq!(available[0].identifier, "TEM-305", "urgent ticket on page 4 ranked first");
    let search_req = fake.requests().into_iter().find(|r| r.body.contains("issues(")).unwrap();
    assert!(search_req.body.contains("eqIgnoreCase"), "{}", search_req.body);

    // list_teams uses separate flat teams + workflowStates queries (under complexity cap).
    let teams = client.list_teams().unwrap();
    assert_eq!(teams.len(), 1);
    assert_eq!(teams[0].key, "TEM");
    assert!(!teams[0].states.nodes.is_empty());
    let team_req = fake.requests().into_iter().find(|r| r.body.contains("teams(")).unwrap();
    assert!(!team_req.body.contains("states("), "teams query must stay flat: {}", team_req.body);
    assert!(fake.requests().iter().any(|r| r.body.contains("workflowStates(")));
}

#[test]
fn fetches_paginated_comments_on_issue_and_claim_and_handles_comment_errors() {
    let fake = FakeLinear::start();
    fake.accept_api_key("k");
    fake.add_issue(issue_json("TEM-70", "Ticket with comments", "Main body", "me/tem-70"));
    fake.add_comment(
        "TEM-70",
        comment_json("c-1", "Alice", "First clarification", "2026-12-01T10:00:00Z"),
    );
    let mut reply = comment_json("c-2", "", "Bot reply", "2026-12-01T10:05:00Z");
    reply["user"] = serde_json::Value::Null;
    reply["botActor"] = serde_json::json!({ "name": "LinearBot" });
    reply["parent"] = serde_json::json!({ "id": "c-1" });
    fake.add_comment("TEM-70", reply);
    let mut ext = comment_json("c-3", "", "From Slack", "2026-12-01T10:10:00Z");
    ext["user"] = serde_json::Value::Null;
    ext["externalUser"] = serde_json::json!({ "name": "Slack User" });
    ext["resolvedAt"] = serde_json::json!("2026-12-01T11:00:00Z");
    fake.add_comment("TEM-70", ext);

    let auth = Auth::new(Arc::new(MemoryStore::default()), fake.endpoints.clone());
    auth.save(Credentials::ApiKey { key: "k".into() }, None).unwrap();
    let client = LinearClient::new(auth);
    let provider = LinearIssueProvider::new(client.clone());

    // Direct fetch via IssueProvider populates comments and author fallbacks.
    let reference = tempest_core::issue::linear::parse_linear_target("TEM-70").unwrap();
    let detail = provider.fetch_issue(Path::new("/"), &reference).unwrap();
    assert_eq!(detail.comments.len(), 3);
    assert!(!detail.comments_truncated);
    let by_id = |id: &str| detail.comments.iter().find(|c| c.id == id).unwrap();
    assert_eq!(by_id("c-1").author, "Alice");
    assert_eq!(by_id("c-2").author, "LinearBot");
    assert_eq!(by_id("c-2").parent_id.as_deref(), Some("c-1"));
    assert_eq!(by_id("c-3").author, "Slack User");
    assert!(by_id("c-3").resolved);

    // Claiming without moving to In Progress also includes comments.
    let claimed_no_move = client
        .claim_issue_for_worktree("TEM-70", "Todo", None, "inst-1", "c-0", Duration::ZERO)
        .unwrap();
    match claimed_no_move {
        ClaimOutcome::Claimed { issue, comments_warning, .. } => {
            assert_eq!(issue.comments.len(), 3);
            assert!(comments_warning.is_none());
        }
        other => panic!("expected Claimed, got {other:?}"),
    }

    // Claiming with state transition includes comments too.
    let claimed = client
        .claim_issue_for_worktree(
            "TEM-70",
            "Todo",
            Some("In Progress"),
            "inst-1",
            "c-1",
            Duration::ZERO,
        )
        .unwrap();
    match claimed {
        ClaimOutcome::Claimed { issue, comments_warning, .. } => {
            assert_eq!(issue.summary.state.name, "In Progress");
            assert_eq!(issue.comments.len(), 3);
            assert!(comments_warning.is_none());
        }
        other => panic!("expected Claimed, got {other:?}"),
    }

    // Comment fetch failure after claim surfaces a non-fatal warning without losing the claim.
    fake.add_issue(issue_json("TEM-71", "Comment failure", "Body", "me/tem-71"));
    fake.set_comments_error(Some("comments query timed out"));
    let claimed_warn = client
        .claim_issue_for_worktree(
            "TEM-71",
            "Todo",
            Some("In Progress"),
            "inst-1",
            "c-2",
            Duration::ZERO,
        )
        .unwrap();
    match claimed_warn {
        ClaimOutcome::Claimed { issue, comments_warning, .. } => {
            assert_eq!(issue.summary.state.name, "In Progress");
            assert!(issue.comments.is_empty());
            assert!(
                comments_warning.as_deref().is_some_and(|w| w.contains("comments query timed out")),
                "expected comments warning, got {comments_warning:?}"
            );
        }
        other => panic!("expected Claimed, got {other:?}"),
    }
    fake.set_comments_error(None);

    // Pagination beyond 50 comments fetches all pages up to 200 and flags truncation past 200.
    fake.add_issue(issue_json("TEM-72", "Many comments", "Body", "me/tem-72"));
    for n in 1..=65 {
        fake.add_comment(
            "TEM-72",
            comment_json(
                &format!("m-{n}"),
                "Matt",
                &format!("Comment #{n}"),
                &format!("2026-12-01T10:{:02}:{:02}Z", n / 60, n % 60),
            ),
        );
    }
    let issue_65 = client.issue("TEM-72").unwrap().unwrap();
    assert_eq!(issue_65.comments.len(), 65);
    assert!(!issue_65.comments_truncated);

    fake.add_issue(issue_json("TEM-73", "Huge thread", "Body", "me/tem-73"));
    for n in 1..=205 {
        fake.add_comment(
            "TEM-73",
            comment_json(
                &format!("h-{n}"),
                "Matt",
                &format!("Entry #{n}"),
                &format!("2026-12-01T{:02}:{:02}:00Z", n / 60, n % 60),
            ),
        );
    }
    let issue_205 = client.issue("TEM-73").unwrap().unwrap();
    assert_eq!(issue_205.comments.len(), 200);
    assert!(issue_205.comments_truncated);
    // Because Linear returns newest first, the 200 fetched comments include #205 and drop #1..#5.
    assert!(issue_205.comments.iter().any(|c| c.body == "Entry #205"));
    assert!(!issue_205.comments.iter().any(|c| c.body == "Entry #1"));

    // F6 & F14: An ANSI-only user.name falls through to externalUser.name, and
    // inline comment quotedText is preserved on IssueDetail.
    fake.add_issue(issue_json("TEM-74", "Esc author", "Body", "me/tem-74"));
    let mut esc_comment = comment_json("esc-1", "\x1b[31m", "Defer this.", "2026-12-01T10:00:00Z");
    esc_comment["externalUser"] = serde_json::json!({ "name": "Rae" });
    esc_comment["quotedText"] = serde_json::json!("Proposed change B");
    fake.add_comment("TEM-74", esc_comment);
    let esc_detail = provider
        .fetch_issue(
            Path::new("/"),
            &tempest_core::issue::linear::parse_linear_target("TEM-74").unwrap(),
        )
        .unwrap();
    assert_eq!(esc_detail.comments[0].author, "Rae");
    assert_eq!(esc_detail.comments[0].quoted_text.as_deref(), Some("Proposed change B"));

    // F2, F3 & F5: A page-2 error containing "not found" must NOT disguise the
    // issue as missing, must NOT block `client.issue`, must NOT report complete,
    // and must preserve the 50 comments already fetched on page 1.
    fake.set_comments_page_error(Some("Comment cursor not found"));
    let direct_err = client.issue_comments("TEM-72").unwrap_err();
    assert!(direct_err.to_string().contains("Comment cursor not found"), "{direct_err}");

    let partial_issue = client.issue("TEM-72").unwrap().expect("issue still loads");
    assert_eq!(partial_issue.comments.len(), 50);
    assert!(partial_issue.comments_truncated);

    let claimed_partial = client
        .claim_issue_for_worktree(
            "TEM-72",
            "Todo",
            Some("In Progress"),
            "inst-1",
            "c-partial",
            Duration::ZERO,
        )
        .unwrap();
    match claimed_partial {
        ClaimOutcome::Claimed { issue, comments_warning, .. } => {
            assert_eq!(issue.comments.len(), 50, "page-1 comments must be preserved");
            assert!(issue.comments_truncated, "partial fetch must flag truncation");
            assert!(
                comments_warning.as_deref().is_some_and(|w| w.contains("Comment cursor not found")),
                "warning must surface page-2 error, got {comments_warning:?}"
            );
        }
        other => panic!("expected Claimed, got {other:?}"),
    }
    fake.set_comments_page_error(None);

    // F9: An oversized final page (> 200 nodes with hasNextPage=false) is still
    // capped at 200 and marked truncated.
    fake.set_comments_ignore_limit(true);
    let (capped, capped_truncated) = client.issue_comments("TEM-73").unwrap();
    assert_eq!(capped.len(), 200);
    assert!(capped_truncated);
    fake.set_comments_ignore_limit(false);

    // F10: A repeated cursor stops cleanly without duplicating comments.
    fake.set_comments_repeat_cursor(true);
    let (deduped, repeat_truncated) = client.issue_comments("TEM-72").unwrap();
    assert_eq!(deduped.len(), 50);
    assert!(repeat_truncated);
    fake.set_comments_repeat_cursor(false);
}

#[test]
fn labels_past_the_first_page_are_read_when_listing_fetching_and_claiming() {
    let fake = FakeLinear::start();
    fake.accept_api_key("k");
    // `linux` is on the third page: 50 come with the issue, then 250.
    let mut names: Vec<String> = (1..=300).map(|n| format!("label-{n}")).collect();
    names.push("linux".into());
    let labels: Vec<_> = names.iter().map(|name| serde_json::json!({ "name": name })).collect();
    let mut many = issue_json("TEM-75", "Many labels", "", "me/tem-75");
    many["labels"] = serde_json::json!({ "nodes": labels });
    fake.add_issue(many);
    let mut few = issue_json("TEM-76", "One label", "", "me/tem-76");
    few["labels"] = serde_json::json!({ "nodes": [{ "name": "Bug" }] });
    fake.add_issue(few);
    let auth = Auth::new(Arc::new(MemoryStore::default()), fake.endpoints.clone());
    auth.save(Credentials::ApiKey { key: "k".into() }, None).unwrap();
    let client = LinearClient::new(auth);
    let of = |issue: &tempest_linear::api::IssueSummary| -> Vec<String> {
        issue.labels.nodes.iter().map(|label| label.name.clone()).collect()
    };
    let label_reads = || fake.requests().iter().filter(|r| r.body.contains("labels(")).count();

    let cfg = LinearRepoConfig { team_key: Some("TEM".into()), ..Default::default() };
    let listed = client.find_available_issues(&cfg).unwrap();
    assert_eq!(of(&listed[0]), names);
    assert_eq!(of(&listed[1]), ["Bug"]);
    assert_eq!(label_reads(), 2, "only the issue with more labels is asked about");
    assert_eq!(of(&client.issue("TEM-75").unwrap().unwrap().summary), names);

    let claim = |target: Option<&str>| {
        client.claim_issue_for_worktree("TEM-75", "Todo", target, "mac", "c-1", Duration::ZERO)
    };
    let labels_of_claim = |target| match claim(target).unwrap() {
        ClaimOutcome::Claimed { issue, .. } => of(&issue.summary),
        other => panic!("expected Claimed, got {other:?}"),
    };
    assert_eq!(labels_of_claim(None), names);
    assert_eq!(labels_of_claim(Some("In Progress")), names);
}

#[test]
fn a_claim_stopped_while_the_issue_is_looked_up_changes_nothing() {
    let fake = FakeLinear::start();
    fake.accept_api_key("k");
    // More labels than come with an issue, so that there is a second lookup.
    let labels: Vec<_> =
        (1..=60).map(|n| serde_json::json!({ "name": format!("label-{n}") })).collect();
    let mut issue = issue_json("TEM-76", "Many labels", "", "me/tem-76");
    issue["labels"] = serde_json::json!({ "nodes": labels });
    fake.add_issue(issue);
    let auth = Auth::new(Arc::new(MemoryStore::default()), fake.endpoints.clone());
    auth.save(Credentials::ApiKey { key: "k".into() }, None).unwrap();
    let client = LinearClient::new(auth);
    let claim = |target: Option<&str>, stopped: &AtomicBool| {
        client
            .claim_issue_for_worktree_unless(
                "TEM-76",
                "Todo",
                target,
                "mac",
                "c-1",
                Duration::ZERO,
                || stopped.load(Ordering::SeqCst),
            )
            .unwrap()
    };

    // Whichever lookup it happens in, also when claiming changes no status.
    for (target, lookup) in [
        (Some("In Progress"), "query IssueWithStates("),
        (Some("In Progress"), "query IssueLabels("),
        (None, "query IssueLabels("),
        (None, "query IssueComments("),
    ] {
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = stopped.clone();
        fake.before_answering(lookup, move || stop.store(true, Ordering::SeqCst));
        assert_eq!(claim(target, &stopped), ClaimOutcome::Stopped, "{target:?}, {lookup}");
        assert!(stopped.load(Ordering::SeqCst), "{lookup} was asked");
    }
    let changes = || fake.requests().iter().filter(|r| r.body.contains("mutation")).count();
    assert_eq!(changes(), 0);
    assert_eq!(fake.issue_state("TEM-76").as_deref(), Some("Todo"));

    // Stopped after the first change, the claim is carried through.
    let stopped = Arc::new(AtomicBool::new(false));
    let stop = stopped.clone();
    fake.before_answering("attachmentCreate(", move || stop.store(true, Ordering::SeqCst));
    assert!(matches!(claim(Some("In Progress"), &stopped), ClaimOutcome::Claimed { .. }));
    assert!(stopped.load(Ordering::SeqCst));
    assert_eq!(fake.issue_state("TEM-76").as_deref(), Some("In Progress"));
}

#[test]
fn everything_waiting_for_a_request_is_done_before_it_is_answered() {
    let fake = FakeLinear::start();
    fake.accept_api_key("k");
    let auth = Auth::new(Arc::new(MemoryStore::default()), fake.endpoints.clone());
    auth.save(Credentials::ApiKey { key: "k".into() }, None).unwrap();
    let done = Arc::new(AtomicUsize::new(0));
    for text in ["query Viewer", "viewer {", "never sent"] {
        let done = done.clone();
        fake.before_answering(text, move || {
            done.fetch_add(1, Ordering::SeqCst);
        });
    }
    LinearClient::new(auth).viewer().unwrap();
    assert_eq!(done.load(Ordering::SeqCst), 2);
}

/// The sign-in is renewed when it is about to run out, or when Linear refuses
/// it, and that can be right before the first change to the issue.
#[test]
fn a_claim_stopped_while_the_sign_in_is_renewed_changes_nothing() {
    for refused in [false, true] {
        let fake = FakeLinear::start();
        fake.add_issue(issue_json("TEM-77", "Task", "", "me/tem-77"));
        let (_, credentials) = signed_in(&fake);
        let store = Arc::new(MemoryStore::default());
        let auth = Auth::new(store.clone(), fake.endpoints.clone());
        auth.save(credentials.clone(), None).unwrap();
        let client = LinearClient::new(auth);

        // Once the issue has been looked up, the sign-in is no longer good.
        let mut stale = credentials;
        let Credentials::OAuth { access_token, expires_at, .. } = &mut stale else {
            panic!("expected OAuth credentials, got {stale:?}");
        };
        if refused {
            *access_token = "revoked".into();
        } else {
            *expires_at = 0;
        }
        fake.before_answering("query IssueWithStates(", move || {
            store.save(&Saved { credentials: stale, account: None }).unwrap();
        });
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = stopped.clone();
        fake.before_answering("grant_type=refresh_token", move || {
            stop.store(true, Ordering::SeqCst);
        });

        let outcome = client
            .claim_issue_for_worktree_unless(
                "TEM-77",
                "Todo",
                Some("In Progress"),
                "mac",
                "c-1",
                Duration::ZERO,
                || stopped.load(Ordering::SeqCst),
            )
            .unwrap();
        assert_eq!(outcome, ClaimOutcome::Stopped, "refused: {refused}");
        assert_eq!(fake.refreshes(), 1, "the sign-in was renewed");
        let sent = fake.requests().iter().filter(|r| r.body.contains("mutation")).count();
        assert_eq!(sent, usize::from(refused), "only what Linear refused was sent");
        assert_eq!(fake.issue_state("TEM-77").as_deref(), Some("Todo"));
        assert_eq!(fake.attachment_claim_id("TEM-77"), None);
    }
}

#[test]
fn labels_that_cannot_all_be_read_are_an_error_and_nothing_is_claimed() {
    let fake = FakeLinear::start();
    fake.accept_api_key("k");
    let labels: Vec<_> =
        (1..=60).map(|n| serde_json::json!({ "name": format!("label-{n}") })).collect();
    let mut issue = issue_json("TEM-75", "Many labels", "", "me/tem-75");
    issue["labels"] = serde_json::json!({ "nodes": labels });
    fake.add_issue(issue);
    let auth = Auth::new(Arc::new(MemoryStore::default()), fake.endpoints.clone());
    auth.save(Credentials::ApiKey { key: "k".into() }, None).unwrap();
    let client = LinearClient::new(auth);
    let cfg = LinearRepoConfig { team_key: Some("TEM".into()), ..Default::default() };
    let claim = || {
        client
            .claim_issue_for_worktree(
                "TEM-75",
                "Todo",
                Some("In Progress"),
                "mac",
                "c-1",
                Duration::ZERO,
            )
            .unwrap_err()
            .to_string()
    };

    // "Not found" is about the page here: the issue is not taken for missing.
    fake.set_labels_page_error(Some((0, "Label cursor not found")));
    for error in [
        client.find_available_issues(&cfg).unwrap_err().to_string(),
        client.issue("TEM-75").unwrap_err().to_string(),
        claim(),
    ] {
        assert!(error.contains("Label cursor not found"), "{error}");
    }
    assert_eq!(fake.issue_state("TEM-75").as_deref(), Some("Todo"));
    assert_eq!(fake.attachment_claim_id("TEM-75"), None);

    // Nor is it kept if they can be read before it is claimed but not after.
    fake.set_labels_page_error(Some((1, "Label page timed out")));
    let error = claim();
    assert!(error.contains("Label page timed out"), "{error}");
    assert!(!error.contains("rollback incomplete"), "{error}");
    let moves = fake.requests().iter().filter(|r| r.body.contains("issueUpdate(")).count();
    assert_eq!(moves, 2, "to In Progress and back");
    assert_eq!(fake.issue_state("TEM-75").as_deref(), Some("Todo"));
    assert_eq!(fake.attachment_claim_id("TEM-75"), None);
    fake.set_labels_page_error(None);

    // A tracker that does not say whether or where there are more, or never
    // comes to the end of them, is not taken to have given them all.
    let more = |cursor| serde_json::json!({ "hasNextPage": true, "endCursor": cursor });
    for (page_info, why) in [
        (serde_json::Value::Null, "missing field `pageInfo`"),
        (more(None), "all the labels of TEM-75"),
        (more(Some("50")), "all the labels of TEM-75"),
    ] {
        fake.set_labels_page_info(page_info);
        for error in [client.find_available_issues(&cfg).unwrap_err().to_string(), claim()] {
            assert!(error.contains(why), "{error}");
        }
        assert_eq!(fake.issue_state("TEM-75").as_deref(), Some("Todo"));
        assert_eq!(fake.attachment_claim_id("TEM-75"), None);
    }
}

#[test]
fn a_key_the_tracker_repeats_in_an_issue_is_not_shown() {
    const KEY: &str = "lin_api_example12345";
    let fake = FakeLinear::start();
    fake.accept_api_key(KEY);
    let auth = Auth::new(Arc::new(MemoryStore::default()), fake.endpoints.clone());
    auth.save(Credentials::ApiKey { key: KEY.into() }, None).unwrap();
    let client = LinearClient::new(auth);
    let mut issue = issue_json("TEM-83", "Repeats the key", "", "me/tem-83");
    issue["identifier"] = serde_json::json!(KEY);
    issue["description"] = serde_json::json!(format!("Sent with \"{KEY}\"."));
    issue["labels"] = serde_json::json!({ "nodes": [{ "name": "Bug" }, { "name": KEY }] });
    fake.add_issue(issue);
    let claim = |target: Option<&str>| {
        client.claim_issue_for_worktree("id-TEM-83", "Todo", target, "mac", "c-1", Duration::ZERO)
    };

    // In what is read of the issue, however deep.
    let read = client.issue("id-TEM-83").unwrap().unwrap();
    assert_eq!(read.summary.identifier, "[REDACTED]");
    assert_eq!(read.description.as_deref(), Some("Sent with \"[REDACTED]\"."));
    let labels: Vec<_> = read.summary.labels.nodes.iter().map(|l| l.name.as_str()).collect();
    assert_eq!(labels, ["Bug", "[REDACTED]"]);

    // In a warning that names the issue.
    fake.set_comments_error(Some("Comments timed out"));
    let ClaimOutcome::Claimed { comments_warning: Some(warning), .. } = claim(None).unwrap() else {
        panic!("expected a claim with a warning");
    };
    assert!(warning.contains("issue [REDACTED]: "), "{warning}");
    assert!(!warning.contains(KEY), "{warning}");
    fake.set_comments_error(None);

    // In an error that lists what the team has.
    let named = serde_json::json!({ "id": "s-1", "name": KEY, "type": "started" });
    fake.set_team_states("TEM", vec![named]);
    let error = claim(Some("In Progress")).unwrap_err().to_string();
    assert!(error.contains("Available statuses: [REDACTED]."), "{error}");
    assert!(!error.contains(KEY), "{error}");

    // In an error that names the issue.
    fake.set_labels_page_info(serde_json::json!({ "hasNextPage": true, "endCursor": null }));
    let error = client.issue("id-TEM-83").unwrap_err().to_string();
    assert_eq!(error, "Linear: Could not read all the labels of [REDACTED].");

    // In why an answer could not be read, which quotes it.
    let mut unreadable = issue_json("TEM-84", "Not a priority", "", "me/tem-84");
    unreadable["priority"] = serde_json::json!(KEY);
    fake.add_issue(unreadable);
    let error = client.issue("TEM-84").unwrap_err().to_string();
    assert!(error.contains("could not read") && error.contains("[REDACTED]"), "{error}");
    assert!(!error.contains(KEY), "{error}");
}

#[test]
fn what_a_sign_in_sends_is_not_shown_when_it_is_refused() {
    let fake = FakeLinear::start();
    let refused = |result: tempest_linear::Result<Credentials>| match result {
        Err(Error::SignInExpired(IssueTracker::Linear, detail)) => detail,
        other => panic!("{other:?}"),
    };

    let detail = refused(refresh(&fake.endpoints, CLIENT_ID, "lin_refresh_example"));
    assert!(detail.starts_with("grant is not valid: "), "{detail}");
    assert!(detail.contains("&refresh_token=[REDACTED]&"), "{detail}");

    let (code, verifier) = ("code-example-1", "verifier-example-1");
    let detail =
        refused(exchange_code(&fake.endpoints, CLIENT_ID, code, verifier, &redirect_uri()));
    assert!(detail.contains("&code=[REDACTED]&"), "{detail}");
    assert!(detail.ends_with("&code_verifier=[REDACTED]"), "{detail}");

    // Repeated as the form had them, encoded.
    let detail = refused(refresh(&fake.endpoints, CLIENT_ID, "demo+token/42="));
    assert!(detail.contains("&refresh_token=[REDACTED]&"), "{detail}");
    let (code, verifier) = ("demo+code/42=", "demo~verifier/42=");
    let detail =
        refused(exchange_code(&fake.endpoints, CLIENT_ID, code, verifier, &redirect_uri()));
    assert!(detail.contains("&code=[REDACTED]&redirect_uri=http%3A%2F%2F"), "{detail}");
    assert!(detail.ends_with("&code_verifier=[REDACTED]"), "{detail}");
}

#[test]
fn archiving_with_a_link_saved_with_the_key_does_not_show_it() {
    const KEY: &str = "lin_api_example12345";
    let fake = FakeLinear::start();
    fake.accept_api_key(KEY);
    let auth = Auth::new(Arc::new(MemoryStore::default()), fake.endpoints.clone());
    auth.save(Credentials::ApiKey { key: KEY.into() }, None).unwrap();
    let client = LinearClient::new(auth);
    let trackers = tempest_core::config::PerTracker {
        linear: LinearIssueProvider::new(client.clone()),
        ptrack: LinearIssueProvider::new(client),
    };
    // Saved by an earlier version, as a server that repeated the key gave it.
    let linked = tempest_core::issue::LinkedIssue {
        source: IssueSource::Linear,
        number: 0,
        title: "Repeats the key".into(),
        url: String::new(),
        repo_slug: None,
        identifier: Some(format!("TEM-83 {KEY}")),
    };
    let archive = || {
        let settings = tempest_core::config::RepoSettings::default();
        tempest_linear::finish_issue(&trackers, &settings, Some(linked.clone()), "tem-83")
    };

    // The tracker answers that there is no such issue, naming it in the error.
    let (Some(warning), None) = archive() else { panic!("expected a warning") };
    assert_eq!(
        warning,
        "Archived tem-83, but could not move Linear issue TEM-83 [REDACTED] to \"Done\": \
         Linear: No Linear issue TEM-83 [REDACTED] found."
    );

    // The tracker cannot be reached.
    drop(fake);
    let (Some(warning), None) = archive() else { panic!("expected a warning") };
    assert!(
        warning
            .starts_with("Archived tem-83, but could not move Linear issue TEM-83 [REDACTED] to"),
        "{warning}"
    );
    assert!(!warning.contains(KEY), "{warning}");
}

/// Keeps a sign-in it cannot read, as a Keychain that is locked does.
struct Unreadable;

impl CredentialStore for Unreadable {
    fn load(&self) -> tempest_linear::Result<Option<Saved>> {
        Err(Error::Store(IssueTracker::Linear, "it is locked".into()))
    }

    fn save(&self, _: &Saved) -> tempest_linear::Result<()> {
        unreachable!("nothing is saved")
    }

    fn clear(&self) -> tempest_linear::Result<()> {
        unreachable!("nothing is cleared")
    }

    fn lock(&self) -> tempest_linear::Result<Box<dyn Send>> {
        Ok(Box::new(()))
    }
}

/// What is said when the worktree `name`, made from the issue `identifier` at
/// `url`, is archived and its issue cannot be moved.
fn archive_warning(auth: &Auth, identifier: &str, url: &str, name: &str) -> String {
    let client = LinearClient::new(auth.clone());
    let trackers = tempest_core::config::PerTracker {
        linear: LinearIssueProvider::new(client.clone()),
        ptrack: LinearIssueProvider::new(client),
    };
    let linked = tempest_core::issue::LinkedIssue {
        source: IssueSource::Linear,
        number: 0,
        title: String::new(),
        url: url.into(),
        repo_slug: None,
        identifier: Some(identifier.into()),
    };
    let settings = tempest_core::config::RepoSettings::default();
    match tempest_linear::finish_issue(&trackers, &settings, Some(linked), name) {
        (Some(warning), None) => warning,
        other => panic!("expected a warning, got {other:?}"),
    }
}

#[test]
fn an_archive_warning_does_not_show_a_key_that_cannot_be_read_or_is_gone() {
    let fake = FakeLinear::start();
    let stores: [(Arc<dyn CredentialStore>, &str); 2] = [
        (Arc::new(Unreadable), "Could not keep the Linear sign-in: it is locked"),
        (
            Arc::new(MemoryStore::default()),
            "Tempest is not connected to Linear. Connect it in Settings → Linear.",
        ),
    ];
    for (store, why) in stores {
        let auth = Auth::new(store, fake.endpoints.clone());
        // Whatever is not an identifier alone may have the key in it.
        let (identifier, name) = ("TEM-83 lin_api_example12345", "tem-83-lin-api-example12345");
        for (identifier, shown, name) in
            [(identifier, "[REDACTED]", name), ("TEM-83", "TEM-83", "tem-83")]
        {
            assert_eq!(
                archive_warning(&auth, identifier, "", name),
                format!(
                    "Archived the worktree, but could not move Linear issue {shown} to \"Done\": {why}"
                )
            );
        }
    }
}

#[test]
fn an_archive_warning_does_not_show_the_key_in_the_link_or_the_worktree_s_name() {
    const KEY: &str = "lin_api_Example_1234567890_abcdefghijklmnopqrstu";
    let fake = FakeLinear::start();
    fake.accept_api_key(KEY);
    fake.add_issue(issue_json("TEM-83", "Fix it", "", "me/tem-83"));
    let auth = Auth::new(Arc::new(MemoryStore::default()), fake.endpoints.clone());
    auth.save(Credentials::ApiKey { key: KEY.into() }, None).unwrap();

    // In the address, whose workspace is read in small letters.
    let url = format!("https://linear.app/{KEY}/issue/TEM-83/fix-it");
    assert_eq!(
        archive_warning(&auth, "TEM-83", &url, "tem-83"),
        "Archived tem-83, but could not move Linear issue TEM-83 to \"Done\": Linear: This \
         worktree belongs to Linear workspace \"[REDACTED]\", but Tempest is connected to \
         \"acme\", where TEM-83 is a different issue."
    );

    // In the address the tracker answers with, in small letters there.
    let mut answered = issue_json("TEM-85", "Fix it", "", "me/tem-85");
    let url = format!("https://linear.app/{}/issue/TEM-85/x", KEY.to_lowercase());
    answered["url"] = serde_json::json!(url);
    fake.add_issue(answered);
    let url = "https://linear.app/acme/issue/TEM-85/x";
    let warning = archive_warning(&auth, "TEM-85", url, "tem-85");
    assert!(warning.contains("Tempest is connected to \"[REDACTED]\", where"), "{warning}");

    // In the name the worktree was given for an identifier with the key, which
    // has it in small letters and without its end.
    let detail: tempest_core::issue::IssueDetail = serde_json::from_value(serde_json::json!({
        "source": "linear", "repoSlug": "", "number": 83, "title": "Fix it", "body": "",
        "url": "", "state": "Todo", "author": "", "identifier": format!("TEM-83 {KEY}"),
    }))
    .unwrap();
    let name = detail.worktree_name();
    assert_eq!(name, "tem-83-lin-api-example-1234567890-abcdefghijklmnop");
    for name in [name.as_str(), "tem-83-lin-api-example12345-2", "x-LIN_API_Example1"] {
        let warning = archive_warning(&auth, "TEM-84", "", name);
        assert!(warning.starts_with("Archived the worktree, but could not move"), "{warning}");
    }
    for name in ["tem-84-replace-lin-api-key", "my-app", "é"] {
        let warning = archive_warning(&auth, "TEM-84", "", name);
        assert!(warning.starts_with(&format!("Archived {name}, but could")), "{warning}");
    }
}

#[test]
fn fetching_a_saved_link_does_not_show_the_trackers_key_in_errors() {
    const KEY: &str = "lin_api_Example_1234567890";
    let fake = FakeLinear::start();
    fake.accept_api_key(KEY);
    let mut answered = issue_json("TEM-85", "Fix it", "", "me/tem-85");
    answered["url"] =
        serde_json::json!(format!("https://linear.app/{}/issue/TEM-85/x", KEY.to_lowercase()));
    fake.add_issue(answered);
    let auth = Auth::new(Arc::new(MemoryStore::default()), fake.endpoints.clone());
    auth.save(Credentials::ApiKey { key: KEY.into() }, None).unwrap();
    let provider = LinearIssueProvider::new(LinearClient::new(auth));

    // Not found: saved identifier with key is redacted.
    let missing = tempest_core::issue::LinkedIssue {
        source: IssueSource::Linear,
        number: 83,
        title: String::new(),
        url: String::new(),
        repo_slug: None,
        identifier: Some(format!("TEM-83 {KEY}")),
    };
    let error = provider.fetch_with_warning(&missing.reference()).unwrap_err();
    assert_eq!(error, "No Linear issue TEM-83 [REDACTED] found.");

    // Workspace mismatch: saved workspace and tracker workspace (in lowercase)
    // are both redacted.
    let wrong_ws = tempest_core::issue::LinkedIssue {
        source: IssueSource::Linear,
        number: 85,
        title: String::new(),
        url: format!("https://linear.app/{KEY}-other/issue/TEM-85/x"),
        repo_slug: None,
        identifier: Some("TEM-85".into()),
    };
    let error = provider.fetch_with_warning(&wrong_ws.reference()).unwrap_err();
    assert!(!error.contains(KEY), "{error}");
    assert!(!error.contains(&KEY.to_lowercase()), "{error}");
    assert_eq!(
        error,
        "That link is to an issue in the [REDACTED]-other workspace, but Tempest is connected \
         to [REDACTED], where TEM-85 is another issue."
    );

    // Line-folded saved warning (`one_line` turned a newline inside the key into
    // a space) is redacted by `without_secret_folded`.
    let folded =
        "The agent did not get 1 image of Linear issue TEM-83 lin_api_ Example_1234567890: busy";
    assert_eq!(
        provider.client().without_secret_folded(folded),
        "The agent did not get 1 image of Linear issue TEM-83 [REDACTED]: busy"
    );
}

#[test]
fn releasing_an_interrupted_claim_only_undoes_our_own_active_claim() {
    use tempest_linear::ReleaseClaimOutcome;

    let fake = FakeLinear::start();
    fake.accept_api_key("lin_api_rel");
    for id in ["TEM-1", "TEM-2", "TEM-3", "TEM-4", "TEM-5"] {
        fake.add_issue(issue_json(id, "Task", "Desc", &format!("me/{id}")));
    }
    let store = MemoryStore::with(Saved {
        credentials: Credentials::ApiKey { key: "lin_api_rel".into() },
        account: None,
    });
    let client = LinearClient::new(Auth::new(Arc::new(store), fake.endpoints.clone()));

    // 1. Normal interrupted claim: restored to Todo and attachment deleted.
    let ClaimOutcome::Claimed { issue, moved, previous_state_id, claim_attachment_id, .. } = client
        .claim_issue_for_worktree(
            "TEM-1",
            "Todo",
            Some("In Progress"),
            "mac-1",
            "claim-1",
            Duration::ZERO,
        )
        .unwrap()
    else {
        panic!("expected TEM-1 claimed");
    };
    assert!(moved);
    assert_eq!(fake.issue_state("TEM-1").as_deref(), Some("In Progress"));
    let released = client
        .release_interrupted_claim(
            &issue.summary.id,
            &issue.summary.url,
            "claim-1",
            true,
            moved,
            "In Progress",
            "Todo",
            previous_state_id.as_deref(),
            claim_attachment_id.as_deref(),
        )
        .unwrap();
    assert_eq!(
        released,
        ReleaseClaimOutcome::Released {
            restored: true,
            restored_to: Some("Todo".into()),
            warnings: vec![],
        }
    );
    assert_eq!(fake.issue_state("TEM-1").as_deref(), Some("Todo"));
    assert_eq!(fake.attachment_claim_id("TEM-1"), None);

    // 2. User manually moved the issue to Done while Tempest was closed:
    //    do NOT revert status, only remove our stale claim attachment.
    let ClaimOutcome::Claimed { issue, moved, previous_state_id, claim_attachment_id, .. } = client
        .claim_issue_for_worktree(
            "TEM-2",
            "Todo",
            Some("In Progress"),
            "mac-1",
            "claim-2",
            Duration::ZERO,
        )
        .unwrap()
    else {
        panic!("expected TEM-2 claimed");
    };
    client.update_issue_state_by_name("TEM-2", "Done").unwrap();
    let released = client
        .release_interrupted_claim(
            &issue.summary.id,
            &issue.summary.url,
            "claim-2",
            true,
            moved,
            "In Progress",
            "Todo",
            previous_state_id.as_deref(),
            claim_attachment_id.as_deref(),
        )
        .unwrap();
    assert_eq!(
        released,
        ReleaseClaimOutcome::Released { restored: false, restored_to: None, warnings: vec![] }
    );
    assert_eq!(fake.issue_state("TEM-2").as_deref(), Some("Done"));
    assert_eq!(fake.attachment_claim_id("TEM-2"), None);

    // 3. Another Tempest overwrote the claim attachment: leave untouched.
    let ClaimOutcome::Claimed { issue, moved, previous_state_id, claim_attachment_id, .. } = client
        .claim_issue_for_worktree(
            "TEM-3",
            "Todo",
            Some("In Progress"),
            "mac-1",
            "claim-3",
            Duration::ZERO,
        )
        .unwrap()
    else {
        panic!("expected TEM-3 claimed");
    };
    // Simulate a competing claim ID.
    let released = client
        .release_interrupted_claim(
            &issue.summary.id,
            &issue.summary.url,
            "claim-other",
            true,
            moved,
            "In Progress",
            "Todo",
            previous_state_id.as_deref(),
            claim_attachment_id.as_deref(),
        )
        .unwrap();
    assert_eq!(released, ReleaseClaimOutcome::AlreadySettled);
    assert_eq!(fake.issue_state("TEM-3").as_deref(), Some("In Progress"));
    assert_eq!(fake.attachment_claim_id("TEM-3").as_deref(), Some("claim-3"));

    // 4. Quit mid-claim (`confirmed = false`):
    //    - Before any mutation (no attachment): untouched (`AlreadySettled`).
    let unmutated = client
        .release_interrupted_claim(
            "TEM-4",
            "https://linear.app/acme/issue/TEM-4",
            "claim-4",
            false,
            false,
            "In Progress",
            "Todo",
            None,
            None,
        )
        .unwrap();
    assert_eq!(unmutated, ReleaseClaimOutcome::AlreadySettled);
    assert_eq!(fake.issue_state("TEM-4").as_deref(), Some("Todo"));
    //    - After attachment and move were written (e.g. quit during verify delay):
    //      resolves fallback available status and restores it.
    let ClaimOutcome::Claimed { issue, .. } = client
        .claim_issue_for_worktree(
            "TEM-5",
            "Todo",
            Some("In Progress"),
            "mac-1",
            "claim-5",
            Duration::ZERO,
        )
        .unwrap()
    else {
        panic!("expected TEM-5 claimed");
    };
    let mid_claim = client
        .release_interrupted_claim(
            &issue.summary.id,
            &issue.summary.url,
            "claim-5",
            false,
            false,
            "In Progress",
            "Todo",
            None,
            None,
        )
        .unwrap();
    assert_eq!(
        mid_claim,
        ReleaseClaimOutcome::Released {
            restored: true,
            restored_to: Some("Todo".into()),
            warnings: vec![],
        }
    );
    assert_eq!(fake.issue_state("TEM-5").as_deref(), Some("Todo"));
    assert_eq!(fake.attachment_claim_id("TEM-5"), None);

    // 5. Different workspace URL is refused without mutating.
    let err = client
        .release_interrupted_claim(
            "TEM-3",
            "https://linear.app/other-org/issue/TEM-3",
            "claim-3",
            true,
            true,
            "In Progress",
            "Todo",
            Some("todo"),
            None,
        )
        .unwrap_err();
    assert!(err.to_string().contains("different issue"), "{err}");
    assert_eq!(fake.issue_state("TEM-3").as_deref(), Some("In Progress"));
}

#[test]
fn an_archive_warning_redacts_unrelated_tokens_and_sign_ins_in_worktree_name() {
    const KEY: &str = "lin_api_Example_1234567890_abcdefghijklmnopqrstu";
    const GH_TOKEN: &str = "ghp_0123456789abcdef0123456789abcdef0123";
    let fake = FakeLinear::start();
    fake.accept_api_key(KEY);
    let auth = Auth::new(Arc::new(MemoryStore::default()), fake.endpoints.clone());
    auth.save(Credentials::ApiKey { key: KEY.into() }, None).unwrap();

    for name in [GH_TOKEN, &format!("build-{GH_TOKEN}"), "alice:orchid-7429@forge.test"] {
        let warning = archive_warning(&auth, "TEM-404", "", name);
        assert!(
            !warning.contains(GH_TOKEN)
                && !warning.contains("alice")
                && !warning.contains("orchid-7429"),
            "credential leaked in tracker archive warning for {name:?}: {warning}"
        );
    }
}
