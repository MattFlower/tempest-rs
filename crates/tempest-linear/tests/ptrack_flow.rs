//! Connecting to a ptrack server and working with its issues, against the
//! stand-in, including beside a Linear with the same identifiers.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tempest_core::browser::snapshot::strip_terminal_escapes;
use tempest_core::config::{IssueTracker, LinearRepoConfig, PerTracker, RepoSettings};
use tempest_core::issue::{
    IssueProvider, IssueSource, SavedImages, issue_agent_prompt, parse_any_issue_target,
};
use tempest_linear::credentials::{CredentialStore, MemoryStore, Saved};
use tempest_linear::fake::{FakeLinear, comment_json, issue_json, ptrack_issue_json};
use tempest_linear::provider::{default_tracker, tracker_of};
use tempest_linear::{
    Auth, ClaimOutcome, Connection, Credentials, Error, IssueQuery, LinearClient,
    LinearIssueProvider, StateTransition,
};

const FULL: &[&str] = &["read", "issues:create"];

fn unconnected() -> LinearClient {
    LinearClient::new(Auth::ptrack(Arc::new(MemoryStore::default())))
}

fn connected(fake: &FakeLinear) -> LinearClient {
    fake.accept_ptrack_key("ptk_test", FULL);
    let client = unconnected();
    client.connect_ptrack(&fake.address(), "ptk_test").unwrap();
    client
}

fn linear_with_key(fake: &FakeLinear) -> LinearClient {
    fake.accept_api_key("lin_api_test");
    LinearClient::new(Auth::new(
        Arc::new(MemoryStore::with(Saved {
            credentials: Credentials::ApiKey { key: "lin_api_test".into() },
            account: None,
        })),
        fake.endpoints.clone(),
    ))
}

#[test]
fn connecting_checks_the_address_the_key_and_what_it_may_do() {
    let fake = FakeLinear::start_ptrack();
    fake.accept_ptrack_key("ptk_full", FULL);
    fake.accept_ptrack_key("ptk_readonly", &["read"]);
    fake.accept_ptrack_key("ptk_noread", &["issues:create"]);
    fake.accept_ptrack_key("found", FULL);
    fake.add_issue(ptrack_issue_json("TEM-9", "New session", "", ""));

    let client = unconnected();
    assert_eq!(
        client.issue("TEM-9").unwrap_err().to_string(),
        "Tempest is not connected to ptrack. Connect it in Settings → ptrack."
    );

    // Nothing is kept until everything checks out.
    for (address, key, why) in [
        ("tracker.example.com", "ptk_full", "starting with http:// or https://"),
        (fake.address().as_str(), "ptk_wrong", "did not accept that key"),
        (fake.address().as_str(), "ptk_noread", "\"Read\" and \"Create and update issues\""),
        ("http://127.0.0.1:9", "ptk_full", "Could not reach ptrack"),
    ] {
        let error = client.connect_ptrack(address, key).unwrap_err().to_string();
        assert!(error.contains(why), "{address} {key}: {error}");
        assert_eq!(client.auth().connection().unwrap(), Connection::NotConnected);
    }

    // A failure that says nothing about the key is not taken for permission,
    // and a server that repeats the key does not get it shown.
    fake.set_update_error(Some("Database unavailable for ptk_full"));
    let error = client.connect_ptrack(&fake.address(), "ptk_full").unwrap_err().to_string();
    assert_eq!(error, "ptrack: Database unavailable for [REDACTED]");
    assert_eq!(client.auth().connection().unwrap(), Connection::NotConnected);
    fake.set_update_error(None);
    // Which must not hide what the message says, whatever the key.
    client.connect_ptrack(&fake.address(), "found").unwrap();
    assert!(client.auth().has_write_scope().unwrap());

    // The server is named by its address, which may be pasted from a page of it.
    let pasted = format!("{}/issue/TEM-9", fake.address());
    let Connection::ApiKey(Some(account)) = client.connect_ptrack(&pasted, " ptk_full \n").unwrap()
    else {
        panic!("expected an account");
    };
    assert_eq!((account.name.as_str(), account.organization), ("Matt", fake.address()));
    assert_eq!(client.auth().server_address().unwrap(), Some(fake.address()));
    assert!(client.auth().has_write_scope().unwrap());

    // A key that cannot change issues connects, and is known to be read-only.
    client.connect_ptrack(&fake.address(), "ptk_readonly").unwrap();
    assert!(!client.auth().has_write_scope().unwrap());
    let error = client.update_issue_state_by_name("TEM-9", "Done").unwrap_err().to_string();
    assert!(error.contains("\"Create and update issues\""), "{error}");
    assert!(!error.contains("Linear"), "{error}");
    assert_eq!(fake.issue_state("TEM-9").as_deref(), Some("Todo"));

    client.auth().disconnect().unwrap();
    assert_eq!(client.auth().connection().unwrap(), Connection::NotConnected);
    assert_eq!(client.auth().server_address().unwrap(), None);
}

#[test]
fn issues_are_listed_fetched_claimed_and_moved() {
    let fake = FakeLinear::start_ptrack();
    fake.add_issue(ptrack_issue_json("TEM-9", "New session", "Do it.", "matt/tem-9-new-session"));
    fake.add_comment(
        "TEM-9",
        comment_json("c1", "Ada", "Mind the gap.", "2026-12-06T10:00:00.000Z"),
    );
    let client = connected(&fake);
    let url = format!("{}/issue/TEM-9", fake.address());

    // Addresses are the connected server's own, not what it guessed.
    let provider = LinearIssueProvider::new(client.clone());
    let listed = provider.list_open_issues(Path::new("/")).unwrap();
    assert_eq!((listed[0].source, &listed[0].url), (IssueSource::Ptrack, &url));
    let reference = parse_any_issue_target(&url, || IssueTracker::Linear).unwrap();
    let detail = provider.fetch_issue(Path::new("/"), &reference).unwrap();
    assert_eq!((detail.source, &detail.url), (IssueSource::Ptrack, &url));
    assert_eq!(detail.branch_name.as_deref(), Some("matt/tem-9-new-session"));
    assert_eq!(detail.comments[0].body, "Mind the gap.");
    let prompt = tempest_core::issue::issue_agent_prompt(&detail, &Default::default());
    assert!(prompt.starts_with(&format!("Work on ptrack issue TEM-9 ({url}).")), "{prompt}");
    assert!(prompt.contains("ptrack's tools") && !prompt.contains("Linear"), "{prompt}");

    let missing = parse_any_issue_target("ptrack:TEM-99", || IssueTracker::Linear).unwrap();
    assert_eq!(
        provider.fetch_issue(Path::new("/"), &missing).unwrap_err(),
        "No ptrack issue TEM-99 found."
    );

    let config = LinearRepoConfig { team_key: Some("TEM".into()), ..Default::default() };
    assert_eq!(client.find_available_issues(&config).unwrap().len(), 1);
    let claimed = client
        .claim_issue_for_worktree(
            "TEM-9",
            "Todo",
            Some("in progress"),
            "this-mac",
            "claim-1",
            Duration::ZERO,
        )
        .unwrap();
    let ClaimOutcome::Claimed { issue, claim_attachment_id: Some(_), .. } = claimed else {
        panic!("expected a claim: {claimed:?}");
    };
    assert_eq!(issue.summary.url, url);
    assert_eq!(fake.issue_state("TEM-9").as_deref(), Some("In Progress"));
    assert_eq!(fake.attachment_claim_id("TEM-9").as_deref(), Some("claim-1"));

    // Archived: only if the worktree's issue is on the connected server.
    let elsewhere = client
        .update_issue_state_to_done("TEM-9", Some("https://other.example"), "Done")
        .unwrap_err()
        .to_string();
    assert!(elsewhere.contains("ptrack server \"https://other.example\""), "{elsewhere}");
    let done = client.update_issue_state_to_done("TEM-9", Some(&fake.address()), "Done").unwrap();
    assert!(matches!(done.transition, StateTransition::Moved { .. }));
    assert_eq!(fake.issue_state("TEM-9").as_deref(), Some("Done"));
    assert_eq!(fake.attachment_claim_id("TEM-9"), None);

    let missing = client.update_issue_state_by_name("TEM-9", "Shipped").unwrap_err();
    assert!(missing.to_string().starts_with("ptrack team TEM has no status named"), "{missing}");
}

#[test]
fn a_link_to_another_server_is_not_asked_about() {
    let fake = FakeLinear::start_ptrack();
    fake.add_issue(ptrack_issue_json("TEM-9", "New session", "", ""));
    let other = FakeLinear::start_ptrack();
    other.add_issue(ptrack_issue_json("TEM-9", "Another issue", "", ""));
    let provider = LinearIssueProvider::new(connected(&fake));
    let link = |server: &FakeLinear| {
        parse_any_issue_target(&format!("{}/issue/TEM-9", server.address()), || {
            IssueTracker::Linear
        })
        .unwrap()
    };
    let error = provider.fetch_issue(Path::new("/"), &link(&other)).unwrap_err();
    assert!(error.contains(&other.address()) && error.contains(&fake.address()), "{error}");
    assert!(other.requests().is_empty(), "the key stays with its own server");

    let nowhere = LinearIssueProvider::new(unconnected());
    let error = nowhere.fetch_issue(Path::new("/"), &link(&fake)).unwrap_err();
    assert!(error.contains("connect it in Settings → ptrack"), "{error}");
}

#[test]
fn the_same_identifier_is_another_issue_in_each_tracker() {
    let linear = FakeLinear::start();
    linear.add_issue(issue_json("TEM-9", "In Linear", "", ""));
    let ptrack = FakeLinear::start_ptrack();
    ptrack.add_issue(ptrack_issue_json("TEM-9", "In ptrack", "", ""));
    let providers = PerTracker {
        linear: LinearIssueProvider::new(linear_with_key(&linear)),
        ptrack: LinearIssueProvider::new(connected(&ptrack)),
    };
    let title = |text: &str, settings: &RepoSettings| {
        let reference = parse_any_issue_target(text, || tracker_of(&providers, settings)).unwrap();
        let provider = &providers[reference.source.tracker().unwrap()];
        provider.fetch_issue(Path::new("/"), &reference).unwrap().title
    };
    let unset = RepoSettings::default();
    let chosen = |tracker| RepoSettings { issue_tracker: Some(tracker), ..Default::default() };

    // Alone it is the repository's tracker's; named, it is what it says.
    assert_eq!(title("tem-9", &unset), "In Linear");
    assert_eq!(title("tem-9", &chosen(IssueTracker::Linear)), "In Linear");
    assert_eq!(title("tem-9", &chosen(IssueTracker::Ptrack)), "In ptrack");
    assert_eq!(title("ptrack:TEM-9", &unset), "In ptrack");
    assert_eq!(title("Linear:tem-9", &chosen(IssueTracker::Ptrack)), "In Linear");
    assert_eq!(
        title("https://linear.app/acme/issue/TEM-9/x", &chosen(IssueTracker::Ptrack)),
        "In Linear"
    );

    // Each provider refuses the other's.
    let reference = parse_any_issue_target("linear:TEM-9", || IssueTracker::Ptrack).unwrap();
    assert!(providers.ptrack.fetch_issue(Path::new("/"), &reference).is_err());

    // A move in one leaves the other alone.
    providers.ptrack.client().update_issue_state_by_name("TEM-9", "Done").unwrap();
    assert_eq!(linear.issue_state("TEM-9").as_deref(), Some("Todo"));
}

#[test]
fn a_repository_that_chose_no_tracker_uses_the_only_one_connected() {
    let none = Connection::NotConnected;
    let some = Connection::ApiKey(None);
    for (linear, ptrack, expected) in [
        (Some(&none), Some(&none), IssueTracker::Linear),
        (Some(&some), Some(&none), IssueTracker::Linear),
        (Some(&some), Some(&some), IssueTracker::Linear),
        (Some(&none), Some(&some), IssueTracker::Ptrack),
        (Some(&none), Some(&Connection::Environment), IssueTracker::Ptrack),
        // A Keychain that would not say changes nothing.
        (None, Some(&some), IssueTracker::Linear),
        (Some(&none), None, IssueTracker::Linear),
    ] {
        assert_eq!(default_tracker(linear, ptrack), expected, "{linear:?} {ptrack:?}");
    }

    let ptrack = FakeLinear::start_ptrack();
    let providers = PerTracker {
        linear: LinearIssueProvider::new(LinearClient::new(Auth::new(
            Arc::new(MemoryStore::default()),
            ptrack.endpoints.clone(),
        ))),
        ptrack: LinearIssueProvider::new(connected(&ptrack)),
    };
    assert_eq!(tracker_of(&providers, &RepoSettings::default()), IssueTracker::Ptrack);
    // Set up for Linear before there was a choice: still Linear.
    let before = RepoSettings { linear: Some(LinearRepoConfig::default()), ..Default::default() };
    assert_eq!(tracker_of(&providers, &before), IssueTracker::Linear);
}

#[test]
fn a_revoked_key_says_where_to_connect_again() {
    let fake = FakeLinear::start_ptrack();
    let client = LinearClient::new(Auth::ptrack(Arc::new(MemoryStore::with(Saved {
        credentials: Credentials::Ptrack {
            address: fake.address(),
            key: "ptk_revoked".into(),
            can_write: true,
        },
        account: None,
    }))));
    let error = client.viewer().unwrap_err();
    assert!(matches!(error, Error::SignInExpired(IssueTracker::Ptrack, _)), "{error:?}");
    assert!(error.to_string().ends_with("Connect again in Settings → ptrack."), "{error}");
    // One request: there is nothing to refresh a key with.
    assert_eq!(fake.requests().len(), 1);
}

/// A sign-in to one server that becomes one to another after some reads.
struct Switching {
    before: Saved,
    after: Saved,
    reads: AtomicUsize,
    switch_after: usize,
}

impl CredentialStore for Switching {
    fn load(&self) -> tempest_linear::Result<Option<Saved>> {
        let switched = self.reads.fetch_add(1, Ordering::SeqCst) >= self.switch_after;
        Ok(Some(if switched { self.after.clone() } else { self.before.clone() }))
    }

    fn save(&self, _: &Saved) -> tempest_linear::Result<()> {
        unreachable!("nothing connects here")
    }

    fn clear(&self) -> tempest_linear::Result<()> {
        unreachable!("nothing disconnects here")
    }

    fn lock(&self) -> tempest_linear::Result<Box<dyn Send>> {
        Ok(Box::new(()))
    }
}

/// Two servers that both have a `TEM-9`, with the same UUID as after an import,
/// and Tempest is connected to the second at any point of the work on the first's.
#[test]
fn work_begun_on_one_server_never_reaches_another() {
    type Work = fn(&LinearClient);
    let read: Work = |client| {
        if let Ok(Some(issue)) = client.issue("TEM-9") {
            let from = if issue.summary.title == "On the first" { "first" } else { "second" };
            assert!(issue.comments.iter().all(|comment| comment.body == from), "{issue:?}");
        }
    };
    let list: Work = |client| {
        let _ = client.search_issues(&IssueQuery::open_mine(), 10, None);
    };
    let start: Work = |client| {
        let _ = client.update_issue_state_by_name("TEM-9", "In Progress");
    };
    let finish: Work = |client| {
        let _ = client.update_issue_state_to_done("TEM-9", None, "Done");
    };
    let claim: Work = |client| {
        let target = Some("In Progress");
        let _ = client.claim_issue_for_worktree("TEM-9", "Todo", target, "i", "c", Duration::ZERO);
    };
    // More labels than come with an issue, so that the rest are asked for.
    let labels: Vec<_> =
        (1..=60).map(|n| serde_json::json!({ "name": format!("label-{n}") })).collect();
    for (name, work) in
        [("read", read), ("list", list), ("start", start), ("finish", finish), ("claim", claim)]
    {
        for switch_after in 1.. {
            let (first, second) = (FakeLinear::start_ptrack(), FakeLinear::start_ptrack());
            let sign_in = |fake: &FakeLinear, place: &str| {
                fake.accept_ptrack_key("ptk_test", FULL);
                let mut issue = ptrack_issue_json("TEM-9", &format!("On the {place}"), "", "");
                issue["labels"] = serde_json::json!({ "nodes": labels });
                fake.add_issue(issue);
                fake.add_comment("TEM-9", comment_json("c1", "Ann", place, "2026-12-01T10:00:00Z"));
                Saved {
                    credentials: Credentials::Ptrack {
                        address: fake.address(),
                        key: "ptk_test".into(),
                        can_write: true,
                    },
                    account: None,
                }
            };
            let store = Arc::new(Switching {
                before: sign_in(&first, "first"),
                after: sign_in(&second, "second"),
                reads: AtomicUsize::new(0),
                switch_after,
            });
            work(&LinearClient::new(Auth::ptrack(store.clone())));
            assert!(second.requests().is_empty(), "{name}, connected after {switch_after} reads");
            if store.reads.load(Ordering::SeqCst) <= switch_after {
                assert!(switch_after > 2, "{name} takes several requests");
                break;
            }
        }
    }

    // Nor does what follows from an issue that was read before.
    let (first, second) = (FakeLinear::start_ptrack(), FakeLinear::start_ptrack());
    first.add_issue(ptrack_issue_json("TEM-9", "On the first", "", ""));
    second.add_issue(ptrack_issue_json("TEM-9", "On the second", "", ""));
    let client = connected(&first);
    let issue = client.issue("TEM-9").unwrap().unwrap();
    second.accept_ptrack_key("ptk_test", FULL);
    client.connect_ptrack(&second.address(), "ptk_test").unwrap();
    let move_it = |client: &LinearClient| {
        client.on_server_of(&issue.summary.url).update_issue_state_by_name("TEM-9", "In Progress")
    };
    assert_eq!(
        move_it(&client).unwrap_err().to_string(),
        format!(
            "ptrack: Tempest is now connected to {}, and this issue is on {}.",
            second.address(),
            first.address()
        )
    );
    assert_eq!(second.issue_state("TEM-9").as_deref(), Some("Todo"));
    client.connect_ptrack(&first.address(), "ptk_test").unwrap();
    assert!(matches!(move_it(&client), Ok(StateTransition::Moved { .. })));
}

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";

/// The issue's images, saved in a scratch worktree, as the agent is told.
fn prompt_with_images(client: &LinearClient, id: &str) -> (tempfile::TempDir, String) {
    let issue = client.issue(id).unwrap().unwrap();
    let detail = tempest_linear::provider::detail(client.tracker(), &issue);
    let worktree = tempfile::tempdir().unwrap();
    let images = client.download_images(&detail).save(worktree.path(), None);
    let prompt = tempest_core::issue::issue_agent_prompt(&detail, &images);
    (worktree, prompt)
}

fn saved(worktree: &tempfile::TempDir, name: &str) -> Option<Vec<u8>> {
    std::fs::read(worktree.path().join(".tempest/issue-images").join(name)).ok()
}

#[test]
fn images_in_a_ptrack_issue_are_downloaded_from_its_server_only() {
    let fake = FakeLinear::start_ptrack();
    let other = FakeLinear::start_ptrack();
    let body = format!(
        "![image.png](/images/10cd) ![same]({0}/images/10cd)\n![b]({0}/images/20ab)\n![gone](/images/30)\n\
         ![out]({1}/images/1) ![up](/images/../graphql) ![web](https://example.com/images/1)",
        fake.address(),
        other.address()
    );
    fake.add_issue(ptrack_issue_json("PTR-1", "Multi-Select", &body, ""));
    fake.add_comment(
        "PTR-1",
        comment_json("c1", "Ada", "![c](/images/40)", "2026-12-06T10:00:00Z"),
    );
    for (path, more) in [("/images/10cd", b"a"), ("/images/20ab", b"b"), ("/images/40", b"c")] {
        fake.add_file(path, &[PNG, more].concat());
    }
    let client = connected(&fake);
    let (worktree, prompt) = prompt_with_images(&client, "PTR-1");
    assert_eq!(saved(&worktree, "image-1.png").unwrap(), [PNG, b"a"].concat());
    assert_eq!(saved(&worktree, "image-2.png").unwrap(), [PNG, b"b"].concat());
    assert_eq!(saved(&worktree, "image-4.png").unwrap(), [PNG, b"c"].concat());
    assert!(prompt.contains("image-1.png (image.png, shown as /images/10cd)"), "{prompt}");
    assert!(prompt.contains("- gone, shown as /images/30: ptrack: HTTP 404"), "{prompt}");
    assert!(!prompt.contains("- out") && !prompt.contains("- web"), "{prompt}");
    assert!(other.requests().is_empty(), "the key stays with its own server");
    let asked: Vec<_> = fake.requests().into_iter().filter(|r| r.path != "/graphql").collect();
    assert_eq!(asked.len(), 4, "{asked:?}");
    assert!(asked.iter().all(|request| request.authorization.as_deref() == Some("ptk_test")));

    // Connected to another server since: its images of the same address are not asked for.
    let issue = client.issue("PTR-1").unwrap().unwrap();
    let detail = tempest_linear::provider::detail(IssueTracker::Ptrack, &issue);
    other.accept_ptrack_key("ptk_other", FULL);
    client.connect_ptrack(&other.address(), "ptk_other").unwrap();
    let before = (fake.requests().len(), other.requests().len());
    let images = client.download_images(&detail).save(worktree.path(), None);
    assert!(
        images
            .warning(client.tracker().name(), "PTR-1")
            .unwrap()
            .contains("Tempest is now connected to"),
        "{images:?}"
    );
    assert_eq!((fake.requests().len(), other.requests().len()), before);
}

#[test]
fn images_in_a_linear_issue_are_downloaded_with_each_kind_of_sign_in() {
    let fake = FakeLinear::start();
    let files = fake.endpoints.files.clone();
    fake.add_file("/files/a/b", PNG);
    fake.add_file("/files/a/d", PNG);
    let body = format!("![shot]({files}/a/b) ![evil]({files}.example/a/b)");
    fake.add_issue(issue_json("TEM-9", "New session", &body, ""));

    let (worktree, prompt) = prompt_with_images(&linear_with_key(&fake), "TEM-9");
    assert_eq!(saved(&worktree, "image-1.png").as_deref(), Some(PNG), "{prompt}");
    assert!(!prompt.contains("could not give you"), "{prompt}");

    // An access token that ran out since the issue was read is refreshed.
    let store = |credentials| Arc::new(MemoryStore::with(Saved { credentials, account: None }));
    let oauth = LinearClient::new(Auth::new(
        store(Credentials::OAuth {
            access_token: fake.access_token(),
            refresh_token: fake.refresh_token(),
            expires_at: u64::MAX,
            scope: "read,write".into(),
        }),
        fake.endpoints.clone(),
    ));
    let issue = oauth.issue("TEM-9").unwrap().unwrap();
    let detail = tempest_linear::provider::detail(IssueTracker::Linear, &issue);
    fake.expire_access_token();
    let images = oauth.download_images(&detail).save(tempfile::tempdir().unwrap().path(), None);
    assert_eq!(images.warning("Linear", "TEM-9"), None);
    assert_eq!(fake.refreshes(), 1);

    // Through Claude there is no sign-in to send, but a signed address.
    let claude = LinearClient::new(Auth::new(
        store(Credentials::Claude { mcp_server: None }),
        fake.endpoints.clone(),
    ));
    let signed = tempest_core::issue::IssueDetail {
        body: format!(
            r#"<linear-image quality="preview">{{"attrs":{{"src":"{files}/a/b?signature=ok"}}}}</linear-image>
            ![late]({files}/a/c?signature=old) ![copy]({files}/a/d?signature=old)
            ![copy]({files}/a/d?signature=ok)"#
        ),
        ..detail
    };
    let worktree = tempfile::tempdir().unwrap();
    let images = claude.download_images(&signed).save(worktree.path(), None);
    assert_eq!(saved(&worktree, "image-1.png").as_deref(), Some(PNG));
    assert_eq!(saved(&worktree, "image-3.png").as_deref(), Some(PNG));
    assert_eq!(
        images.warning("Linear", "TEM-9").as_deref(),
        Some("The agent did not get 1 image of Linear issue TEM-9: Linear: HTTP 401")
    );
    assert_eq!(fake.requests().last().unwrap().authorization, None);
}

#[test]
fn a_key_the_server_sends_back_broken_up_is_not_shown() {
    let fake = FakeLinear::start_ptrack();
    fake.accept_ptrack_key("ptk_demo1234", FULL);
    let client = unconnected();
    client.connect_ptrack(&fake.address(), "ptk_demo1234").unwrap();
    let update_error = |message: &str| {
        fake.set_update_error(Some(message));
        client.update_issue_state("id-TEM-1", "s-1").unwrap_err().to_string()
    };

    let broken_up =
        ["ptk_\x1b[0mdemo1234", "ptk_\x1b(Bdemo1234", "ptk_\rdemo1234", "ptk_\n  demo1234"];
    for (number, key) in (1..).zip(broken_up) {
        // As `tempest worktree create --from-issue` prints it.
        let error = strip_terminal_escapes(&update_error(&format!("{key} may not do that")));
        assert_eq!(error, "ptrack: [REDACTED] may not do that", "{key:?}");

        // As an agent is given it.
        let identifier = format!("TEM-{number}");
        fake.add_issue(ptrack_issue_json(&identifier, &format!("Sent {key}"), key, ""));
        let issue = client.issue(&identifier).unwrap().unwrap();
        let detail = tempest_linear::provider::detail(IssueTracker::Ptrack, &issue);
        let prompt = issue_agent_prompt(&detail, &SavedImages::default());
        assert!(prompt.contains("Sent [REDACTED]"), "{prompt}");
        assert!(!prompt.contains("demo1234"), "{prompt}");
    }

    // The rest of a message stays, as it is read for what went wrong.
    let error = update_error("Issue not found for ptk_\x1b[0mdemo1234");
    assert_eq!(error, "ptrack: Issue not found for [REDACTED]");
}

#[test]
fn ptrack_lookup_errors_hide_keys_in_uppercase_ids_and_server_addresses() {
    const KEY: &str = "Demo1234";
    let fake = FakeLinear::start_ptrack();
    fake.accept_ptrack_key(KEY, FULL);

    // F11: A normalized uppercase identifier that repeats the key is redacted.
    let auth = Auth::ptrack(Arc::new(MemoryStore::with(Saved {
        credentials: Credentials::Ptrack {
            address: fake.address(),
            key: KEY.into(),
            can_write: true,
        },
        account: None,
    })));
    let provider = LinearIssueProvider::new(LinearClient::new(auth));
    let parsed = parse_any_issue_target("ptrack:Demo1234-7", || IssueTracker::Ptrack).unwrap();
    assert_eq!(parsed.identifier.as_deref(), Some("DEMO1234-7"));
    let error = provider.fetch_with_warning(&parsed).unwrap_err();
    assert_eq!(error, "No ptrack issue [REDACTED]-7 found.");

    // F9: Server mismatch hides the key in both `wanted` and `connected`.
    let auth = Auth::ptrack(Arc::new(MemoryStore::with(Saved {
        credentials: Credentials::Ptrack {
            address: format!("https://{}.example", KEY.to_lowercase()),
            key: KEY.into(),
            can_write: true,
        },
        account: None,
    })));
    let provider = LinearIssueProvider::new(LinearClient::new(auth));
    let other =
        parse_any_issue_target("https://old.example/issue/PT-7", || IssueTracker::Ptrack).unwrap();
    let error = provider.fetch_with_warning(&other).unwrap_err();
    assert!(!error.contains(&KEY.to_lowercase()), "{error}");
    assert_eq!(
        error,
        "That link is to an issue on https://old.example, but Tempest is connected to the \
         ptrack server https://[REDACTED].example."
    );

    // F7/F10: Signed out, a saved ptrack server address is hidden too.
    let signed_out = LinearIssueProvider::new(unconnected());
    let saved_with_key = tempest_core::issue::LinkedIssue {
        source: IssueSource::Ptrack,
        number: 7,
        title: String::new(),
        url: format!("https://{}.example/issue/PT-7", KEY.to_lowercase()),
        repo_slug: None,
        identifier: Some("PT-7".into()),
    };
    let error = signed_out.fetch_with_warning(&saved_with_key.reference()).unwrap_err();
    assert!(!error.contains(&KEY.to_lowercase()), "{error}");
    assert_eq!(
        error,
        "[REDACTED] is not a tracker Tempest is connected to. If it is your ptrack server, \
         connect it in Settings → ptrack."
    );

    // F12/F16/F20: Incoming tracker answers (both data and GraphQL errors)
    // strip uppercase and lowercase copies of a mixed-case key.
    let auth = Auth::ptrack(Arc::new(MemoryStore::with(Saved {
        credentials: Credentials::Ptrack {
            address: fake.address(),
            key: KEY.into(),
            can_write: true,
        },
        account: None,
    })));
    let client = LinearClient::new(auth);
    let provider = LinearIssueProvider::new(client.clone());
    fake.add_issue(ptrack_issue_json(
        "PT-20",
        &format!("Investigate {} and {}", KEY.to_uppercase(), KEY.to_lowercase()),
        "",
        "",
    ));
    let fetched = client.issue("PT-20").unwrap().unwrap();
    assert_eq!(fetched.summary.title, "Investigate [REDACTED] and [REDACTED]");

    fake.set_update_error(Some(&format!("Access denied to {}-7", KEY.to_uppercase())));
    let err = client.update_issue_state("id-PT-20", "s-1").unwrap_err().to_string();
    assert_eq!(err, "ptrack: Access denied to [REDACTED]-7");
    fake.set_update_error(None);

    // F13: Accepted short ptrack keys (< 8 bytes) are still redacted from
    // saved text and worktree names.
    const SHORT_KEY: &str = "demo123";
    let short_auth = Auth::ptrack(Arc::new(MemoryStore::with(Saved {
        credentials: Credentials::Ptrack {
            address: fake.address(),
            key: SHORT_KEY.into(),
            can_write: true,
        },
        account: None,
    })));
    let short_client = LinearClient::new(short_auth);
    assert_eq!(
        short_client.without_secret("tracker replied demo123"),
        "tracker replied [REDACTED]"
    );
    assert_eq!(
        short_client.redact_kept_secret_prompt("Work on PT-1: demo123"),
        "Work on PT-1: [REDACTED]"
    );
    assert!(short_client.is_secret_in_name("pt-1-demo123"));
    let _ = provider;
}
