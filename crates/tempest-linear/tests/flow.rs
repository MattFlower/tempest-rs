//! Signing in, keeping the sign-in fresh, and asking about issues, against
//! the stand-in Linear.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tempest_core::issue::{IssueProvider, IssueSource};
use tempest_linear::credentials::MemoryStore;
use tempest_linear::fake::{FakeLinear, browser_get, issue_json};
use tempest_linear::oauth::{CLIENT_ID, SignIn};
use tempest_linear::{Auth, Connection, Credentials, Error, LinearClient, LinearIssueProvider};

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
    assert_eq!(scope, "read");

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
    assert_eq!(client.issue("TEM-1").unwrap_err(), Error::NotConnected);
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
    assert!(matches!(client.viewer_for(&bad), Err(Error::SignInExpired(_))));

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
            Err::<(), _>(Error::Store("the Keychain is locked".into()))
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
}
