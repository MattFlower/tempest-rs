//! Who is let in, over real TLS on loopback (docs/companion-api.md,
//! "Security"): pairing works, and a wrong code, an expired code, a
//! reused code, a removed phone, a replayed signature, a signature from
//! another key and an unpaired client are each refused. Nothing but
//! `hello` is given to a caller without a session.

mod common;

use std::time::Duration;

use common::{Daemon, Phone, kind, loopback};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tempest_companion::auth::Limits;
use tempest_companion::listen;
use tempest_companion::net::{self, Network, Target};
use tempest_core::companion::store::{
    Offer, Settings, base64_decode, check_digits, is_private, pair_message,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::protocol::Message;

fn quick() -> Limits {
    Limits { approval: Duration::from_secs(5), ..Limits::default() }
}

/// 200 would mean herdr-core answered; these daemons have none, so a
/// request that got through the door is told so.
const LET_IN: u16 = 503;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_phone_pairs_and_then_proves_its_key_for_each_session() {
    let daemon = Daemon::start(quick());
    let phone = Phone::new("  Sam's iPhone\n");

    // The Mac shows the phone's name, where it is, and its check digits,
    // and only its user's Allow lets it in.
    let (offer, code) = daemon.show_code();
    let request = phone.pair_request(&daemon.fingerprint, &code);
    let ((status, reply), shown) =
        tokio::join!(daemon.post("/v1/pair", &request), daemon.decide(true));
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["phoneId"], phone.id.as_str());
    assert_eq!(shown["id"], offer.id.as_str());
    assert_eq!(shown["waiting"]["name"], "Sam's iPhone");
    assert_eq!(shown["waiting"]["from"], "127.0.0.1");
    assert_eq!(shown["waiting"]["check"], check_digits(&phone.public_key).as_str());
    let kept = daemon.files.read_phones().unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!((kept[0].id.as_str(), kept[0].name.as_str()), (phone.id.as_str(), "Sam's iPhone"));
    assert_eq!(kept[0].public_key, phone.public_key);
    assert!(daemon.files.read_offer().is_none(), "the code is spent");
    assert_eq!(daemon.auth.report().0.unwrap().outcome.as_deref(), Some("paired"));

    // A session for a signed challenge, and with it the API.
    let token = daemon.session(&phone).await.unwrap();
    let (status, reply) = daemon.get("/v1/agents", Some(&token)).await;
    assert_eq!((status, kind(&reply)), (LET_IN, "herdr_core_unavailable"));
    let (status, reply) = daemon.get("/v1/nothing", Some(&token)).await;
    assert_eq!((status, kind(&reply)), (404, "not_found"));
    let mut socket = daemon.events("", Some(&token)).await.expect("the stream opens");
    assert!(matches!(socket.next().await, Some(Ok(Message::Text(_)))), "a snapshot");
    assert!(daemon.auth.report().1.contains_key(&phone.id), "it was seen");

    // The same key pairing again replaces its entry.
    daemon.pair(&phone).await;
    assert_eq!(daemon.files.read_phones().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_but_hello_without_a_session() {
    let daemon = Daemon::start(quick());
    let (status, hello) = daemon.get("/v1/hello", None).await;
    assert_eq!(status, 200);
    assert_eq!(hello["name"], "tempest-companion");

    let strangers_token = "c29tZXRoaW5nIG1hZGUgdXA";
    for token in [None, Some(strangers_token), Some("")] {
        for (method, path) in [
            ("GET", "/v1/worktrees"),
            ("GET", "/v1/agents"),
            ("GET", "/v1/events"),
            ("GET", "/v1/terminals/a-1/stream"),
            ("POST", "/v1/terminals/a-1/stream"),
            ("GET", "/v1/terminals/a-1/stream?history=5"),
            ("GET", "/v1/agents/a-1/screen"),
            ("GET", "/v1/agents/a-1/history"),
            ("POST", "/v1/agents/a-1/send"),
            ("POST", "/v1/agents/a-1/keys"),
            ("POST", "/v1/agents/a-1/interrupt"),
            ("POST", "/v1/agents/a-1/seen"),
            ("GET", "/v1/agents/..%2f..%2fhello/screen"),
            ("GET", "/v1/nothing"),
            ("GET", "/"),
            ("GET", "/v1/pair"),
            ("GET", "/v1/auth/session"),
            ("POST", "/v1/hello"),
            ("POST", "/v1/agents"),
            ("DELETE", "/v1/agents"),
            ("GET", "/v1/launch-options"),
            ("POST", "/v1/worktrees"),
            ("GET", "/v1/notifications"),
            ("POST", "/v1/notifications"),
            ("GET", "/v1/notifications/key"),
            ("POST", "/v1/notifications/key"),
            ("GET", "/v1/notifications/key?x=/v1/hello"),
            ("GET", "/v1/notifications/log"),
            ("GET", "/v2/hello"),
            ("GET", "/v1/hello/"),
            ("GET", "/v1//agents"),
            ("GET", "/v1/agents?x=/v1/hello"),
        ] {
            let (status, reply) = daemon.request(method, path, token, None).await;
            assert_eq!((status, kind(&reply)), (401, "unauthorized"), "{method} {path}");
        }
        assert!(daemon.events("", token).await.is_err(), "the stream wants a session too");
        assert!(daemon.stream("a-1", token).await.is_err(), "and a terminal's stream");
    }
    // The fixed token of the builds before pairing opens nothing.
    assert!(!daemon.files.old_token().exists());
    let (status, _) = daemon.get("/v1/agents", Some("dev")).await;
    assert_eq!(status, 401);

    // A body too large to be a request is not read.
    let huge = json!({ "code": "x".repeat(64 * 1024) });
    let (status, _) = daemon.post("/v1/pair", &huge).await;
    assert_eq!(status, 413);
}

/// What a phone with a session cannot say when it starts work
/// (docs/companion-api.md, "What a phone cannot say"). All of it is refused
/// before herdr-core is asked, which these daemons do not have: what is
/// allowed gets as far as [`LET_IN`].
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_a_phone_names_becomes_an_option_a_path_or_a_command() {
    let daemon = Daemon::start(quick());
    // A repository Tempest has, and so a worktree: itself.
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("app");
    std::fs::create_dir(&repo).unwrap();
    let git = |args: &[&str]| {
        let done = std::process::Command::new("git").args(args).current_dir(&repo).output();
        assert!(done.unwrap().status.success(), "git {args:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    let who = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
    git(&[&who[..], &["commit", "-q", "--allow-empty", "-m", "first"]].concat());
    let paths = daemon.paths.clone();
    let added = repo.to_string_lossy().into_owned();
    let repo_id = tokio::task::spawn_blocking(move || {
        let resolver = tempest_core::config::PathResolver::default();
        let mut manager =
            tempest_core::worktree::WorktreeManager::load(paths, resolver, &|_| false);
        manager.add_repo(&added).unwrap();
        manager.repos()[0].id.clone()
    })
    .await
    .unwrap();
    daemon.hub.look_for_worktrees(&daemon.paths);
    let here = daemon.hub.worktrees()[0].clone();

    let phone = Phone::new("Sam's iPhone");
    daemon.pair(&phone).await;
    let token = daemon.session(&phone).await.unwrap();
    let mut next = 0;
    let mut body = |mut more: Value| {
        next += 1;
        more["requestId"] = format!("request-{next}").into();
        more["epoch"] = daemon.hub.epoch().into();
        more
    };
    let set = |mut value: Value, pointer: &str, to: &Value| {
        let (parent, field) = pointer.rsplit_once('/').unwrap();
        value.pointer_mut(parent).unwrap()[field] = to.clone();
        value
    };
    let agent = json!({ "kind": "claude", "mode": "normal", "prompt": "hello" });
    let launch = json!({ "worktreeId": here.id, "agent": agent });
    let create = json!({
        "repoId": repo_id, "name": "fix", "title": "Fix it", "branch": { "name": "sam/fix" },
        "agent": agent,
    });
    for (path, fine) in [("/v1/agents", &launch), ("/v1/worktrees", &create)] {
        let (status, reply) = daemon.say(path, &token, body(fine.clone())).await;
        assert_eq!((status, kind(&reply)), (LET_IN, "herdr_core_unavailable"), "{path}");
    }

    let never = [
        "-x",
        "--upload-pack=touch pwned",
        "/etc/passwd",
        "../up",
        "a/../b",
        "a\nb",
        "a\u{0}b",
        "a\u{1b}[31m",
        "$(touch pwned)",
        "a;touch pwned",
        "a'b",
        "",
    ];
    let mut refused: Vec<(&str, Value, &str)> = Vec::new();
    for bad in never {
        refused.push(("/v1/worktrees", set(create.clone(), "/name", &bad.into()), "bad_request"));
        for existing in [false, true] {
            let branch = json!({ "name": bad, "existing": existing });
            refused.push(("/v1/worktrees", set(create.clone(), "/branch", &branch), "bad_request"));
        }
        for (path, whole) in [("/v1/agents", &launch), ("/v1/worktrees", &create)] {
            for field in ["/agent/model", "/agent/effort", "/agent/mode", "/agent/kind"] {
                refused.push((path, set(whole.clone(), field, &bad.into()), "bad_request"));
            }
        }
        // Named by the ids the daemon gave out, and nothing like them.
        let to = bad.into();
        refused.push(("/v1/agents", set(launch.clone(), "/worktreeId", &to), "worktree_not_found"));
        refused.push((
            "/v1/worktrees",
            set(create.clone(), "/repoId", &to),
            "repository_not_found",
        ));
    }
    for title in ["-x", "--help", "two\nlines", "a\u{1b}[31m", "a\u{0}b", "a\u{202e}b"] {
        let bad = set(create.clone(), "/title", &title.into());
        refused.push(("/v1/worktrees", bad, "bad_request"));
    }
    // A real one's path, name, or part of its id.
    for near in [here.path.as_str(), here.name.as_str(), "app", &here.id[..here.id.len() - 1]] {
        let bad = set(launch.clone(), "/worktreeId", &near.into());
        refused.push(("/v1/agents", bad, "worktree_not_found"));
    }
    for near in [repo.to_str().unwrap(), "app", &repo_id[..repo_id.len() - 1]] {
        let bad = set(create.clone(), "/repoId", &near.into());
        refused.push(("/v1/worktrees", bad, "repository_not_found"));
    }
    // Bypass, by any name.
    for mode in ["bypass", "bypassPermissions", "auto", "acceptEdits", "Normal", "dontAsk"] {
        for (path, whole) in [("/v1/agents", &launch), ("/v1/worktrees", &create)] {
            refused.push((path, set(whole.clone(), "/agent/mode", &mode.into()), "bad_request"));
        }
    }
    let codex = set(launch.clone(), "/agent/kind", &"codex".into());
    refused.push(("/v1/agents", set(codex, "/agent/mode", &"plan".into()), "bad_request"));
    // A prompt an agent would run in a shell.
    for (path, whole) in [("/v1/agents", &launch), ("/v1/worktrees", &create)] {
        let bad = set(whole.clone(), "/agent/prompt", &"look\n!touch pwned".into());
        refused.push((path, bad, "shell_input_off"));
    }
    for (path, bad, expected) in refused {
        let (status, reply) = daemon.say(path, &token, body(bad.clone())).await;
        assert_eq!(kind(&reply), expected, "{path} {bad}: {reply}");
        let meant = match expected {
            "bad_request" => 400,
            "shell_input_off" => 403,
            _ => 404,
        };
        assert_eq!(status, meant, "{path} {bad}");
    }

    // One from an earlier run, and one without a usable id.
    let mut stale = body(launch.clone());
    stale["epoch"] = "an-earlier-run".into();
    let (status, reply) = daemon.say("/v1/agents", &token, stale).await;
    assert_eq!((status, kind(&reply)), (409, "epoch_changed"));
    let mut unnamed = body(create.clone());
    unnamed["requestId"] = "../../x".into();
    let (status, reply) = daemon.say("/v1/worktrees", &token, unnamed).await;
    assert_eq!((status, kind(&reply)), (400, "bad_request"));

    // Nothing was made or run, and nothing of it is in the log.
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    assert_eq!(std::fs::read_dir(&repo).unwrap().count(), 1, "only .git");
    let log = std::fs::read_to_string(daemon.files.log()).unwrap_or_default();
    assert!(!log.contains("touch") && !log.contains("hello"), "{log}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_tls_to_the_pinned_certificate() {
    let daemon = Daemon::start(quick());
    // Plain HTTP gets no answer at all.
    let mut plain = tokio::net::TcpStream::connect(("127.0.0.1", daemon.port)).await.unwrap();
    plain.write_all(b"GET /v1/hello HTTP/1.1\r\nHost: localhost\r\n\r\n").await.unwrap();
    let mut reply = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), plain.read_to_end(&mut reply)).await;
    assert!(!String::from_utf8_lossy(&reply).contains("HTTP/1.1"), "{reply:?}");
    // A phone that pinned another certificate does not talk to this one.
    let other = "00".repeat(32);
    assert!(common::connect(daemon.port, &other).await.is_err());
    assert!(common::connect(daemon.port, &daemon.fingerprint).await.is_ok());
    // The app's own check goes the same way, and loopback is told the version.
    let hello =
        tempest_core::companion::probe_hello(&daemon.files, daemon.port, Duration::from_secs(2))
            .unwrap();
    assert_eq!(hello.version, env!("CARGO_PKG_VERSION"));
    // TLS 1.2 is not spoken.
    let config = daemon.serving.tls.config();
    assert!(config.alpn_protocols == vec![b"http/1.1".to_vec()]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wrong_code_is_refused_and_five_cancel_the_code() {
    let daemon = Daemon::start(quick());
    let phone = Phone::new("Guesser");
    // With no code open, and with a wrong one, the answer is the same:
    // a stranger cannot tell that a code is open.
    let guess = phone.pair_request(&daemon.fingerprint, &"0".repeat(32));
    let closed = daemon.post("/v1/pair", &guess).await;
    assert_eq!((closed.0, kind(&closed.1)), (403, "pairing_closed"));
    assert!(daemon.auth.report().0.is_none(), "nothing to count against");

    let (_, code) = daemon.show_code();
    for tries in 1..=4 {
        let wrong = daemon.post("/v1/pair", &guess).await;
        assert_eq!(wrong, closed, "the same answer as with no code open");
        let pairing = daemon.auth.report().0.unwrap();
        assert_eq!((pairing.wrong_codes, pairing.limit), (tries, 5));
        assert_eq!(pairing.last_wrong_from.as_deref(), Some("127.0.0.1"));
        assert_eq!(pairing.outcome, None);
    }
    daemon.post("/v1/pair", &guess).await;
    let pairing = daemon.auth.report().0.unwrap();
    assert_eq!(pairing.outcome.as_deref(), Some("tooManyWrongCodes"));
    assert!(daemon.files.read_offer().is_none());
    // The right code is no use now.
    let right = phone.pair_request(&daemon.fingerprint, &code);
    let (status, reply) = daemon.post("/v1/pair", &right).await;
    assert_eq!((status, kind(&reply)), (403, "pairing_closed"));
    assert!(daemon.files.read_phones().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expired_code_is_refused() {
    let daemon = Daemon::start(quick());
    let phone = Phone::new("Late");
    // Shown six minutes ago.
    let (offer, code) = Offer::new(tempest_core::time::now_ms() - 6 * 60_000);
    daemon.files.write_offer(&offer).unwrap();
    let request = phone.pair_request(&daemon.fingerprint, &code);
    let (status, reply) = daemon.post("/v1/pair", &request).await;
    assert_eq!((status, kind(&reply)), (403, "pairing_closed"));
    assert_eq!(daemon.auth.report().0.unwrap().outcome.as_deref(), Some("expired"));
    assert!(daemon.files.read_offer().is_none());

    // A file that claims a longer life, or a time yet to come, is not
    // believed either.
    let (mut offer, code) = Offer::new(tempest_core::time::now_ms() - 6 * 60_000);
    offer.expires_at = u64::MAX;
    daemon.files.write_offer(&offer).unwrap();
    let request = phone.pair_request(&daemon.fingerprint, &code);
    assert_eq!(kind(&daemon.post("/v1/pair", &request).await.1), "pairing_closed");
    let (offer, code) = Offer::new(tempest_core::time::now_ms() + 60 * 60_000);
    daemon.files.write_offer(&offer).unwrap();
    let request = phone.pair_request(&daemon.fingerprint, &code);
    assert_eq!(kind(&daemon.post("/v1/pair", &request).await.1), "pairing_closed");
    assert!(daemon.files.read_phones().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_code_works_once() {
    let daemon = Daemon::start(quick());
    let first = Phone::new("First");
    let (offer, code) = daemon.show_code();
    let request = first.pair_request(&daemon.fingerprint, &code);
    let ((status, _), _) = tokio::join!(daemon.post("/v1/pair", &request), daemon.decide(true));
    assert_eq!(status, 200);

    let second = Phone::new("Second");
    let again = second.pair_request(&daemon.fingerprint, &code);
    let (status, reply) = daemon.post("/v1/pair", &again).await;
    assert_eq!((status, kind(&reply)), (403, "pairing_closed"));
    // Even if its file is put back.
    daemon.files.write_offer(&offer).unwrap();
    let (status, reply) = daemon.post("/v1/pair", &again).await;
    assert_eq!((status, kind(&reply)), (403, "pairing_closed"));
    assert!(daemon.files.read_offer().is_none(), "a spent code's file is deleted");
    // A code left behind by an earlier run of the daemon is not opened
    // by the next one, which never counted its wrong tries.
    let (left_over, _) = Offer::new(tempest_core::time::now_ms());
    daemon.files.write_offer(&left_over).unwrap();
    let _restarted = tempest_companion::auth::Auth::new(
        daemon.files.clone(),
        daemon.fingerprint.clone(),
        quick(),
    );
    assert!(daemon.files.read_offer().is_none());
    assert_eq!(daemon.files.read_phones().unwrap().len(), 1);
    assert!(
        matches!(daemon.session(&second).await, Err((401, reply)) if kind(&reply) == "not_paired")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_mac_must_allow_a_phone_and_only_one_waits() {
    let daemon =
        Daemon::start(Limits { approval: Duration::from_millis(200), ..Limits::default() });
    // Denied.
    let phone = Phone::new("Not mine");
    let (_, code) = daemon.show_code();
    let request = phone.pair_request(&daemon.fingerprint, &code);
    let ((status, reply), _) =
        tokio::join!(daemon.post("/v1/pair", &request), daemon.decide(false));
    assert_eq!((status, kind(&reply)), (403, "approval_denied"));
    assert_eq!(daemon.auth.report().0.unwrap().outcome.as_deref(), Some("denied"));
    // The code went with the refusal.
    assert_eq!(kind(&daemon.post("/v1/pair", &request).await.1), "pairing_closed");

    // Nobody answers: the phone is not let in by default.
    let (_, code) = daemon.show_code();
    let request = phone.pair_request(&daemon.fingerprint, &code);
    let (status, reply) = daemon.post("/v1/pair", &request).await;
    assert_eq!((status, kind(&reply)), (408, "approval_timeout"));
    assert_eq!(daemon.auth.report().0.unwrap().outcome.as_deref(), Some("timedOut"));

    // While one phone waits, a second with the same (stolen) code is
    // turned away, and an Allow meant for another phone lets nobody in.
    let (offer, code) = daemon.show_code();
    let request = phone.pair_request(&daemon.fingerprint, &code);
    let thief = Phone::new("Thief");
    let stolen = thief.pair_request(&daemon.fingerprint, &code);
    let waiting = daemon.post("/v1/pair", &request);
    let meanwhile = async {
        while daemon.auth.report().0.is_none_or(|pairing| pairing.waiting.is_none()) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let refused = daemon.post("/v1/pair", &stolen).await;
        daemon
            .files
            .write_decision(&tempest_core::companion::store::Decision {
                id: offer.id.clone(),
                phone_id: thief.id.clone(),
                allow: true,
            })
            .unwrap();
        refused
    };
    let ((status, reply), refused) = tokio::join!(waiting, meanwhile);
    assert_eq!((refused.0, kind(&refused.1)), (403, "pairing_closed"));
    assert_eq!(daemon.auth.report().0.unwrap().other_phones, 1, "the Mac's user is told");
    assert_eq!((status, kind(&reply)), (408, "approval_timeout"));
    assert!(daemon.files.read_phones().unwrap().is_empty(), "nobody was allowed");

    // An Allow left over from before does not let the next phone in.
    daemon
        .files
        .write_decision(&tempest_core::companion::store::Decision {
            id: "old".into(),
            phone_id: phone.id.clone(),
            allow: true,
        })
        .unwrap();
    let (_, code) = daemon.show_code();
    let request = phone.pair_request(&daemon.fingerprint, &code);
    assert_eq!(kind(&daemon.post("/v1/pair", &request).await.1), "approval_timeout");
    assert!(daemon.files.read_phones().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_phone_must_hold_the_key_it_registers() {
    let daemon = Daemon::start(quick());
    let phone = Phone::new("Phone");
    let other = Phone::new("Other");
    let (_, code) = daemon.show_code();
    let good = phone.pair_request(&daemon.fingerprint, &code);
    let with = |field: &str, value: Value| {
        let mut request = good.clone();
        request[field] = value;
        request
    };
    for (what, request) in [
        // Someone else's key, with a signature that is not its own.
        ("another key", with("publicKey", json!(other.public_key))),
        (
            "a signature for another Mac",
            with(
                "signature",
                json!(phone.sign(&pair_message(&"11".repeat(32), &code, &phone.public_key))),
            ),
        ),
        ("not a point", with("publicKey", json!("AAAA"))),
        (
            "a point off the curve",
            with("publicKey", json!(tempest_core::companion::store::base64_encode(&[4u8; 65]))),
        ),
        ("no signature", with("signature", json!(""))),
    ] {
        let (status, reply) = daemon.post("/v1/pair", &request).await;
        assert_eq!((status, kind(&reply)), (400, "bad_request"), "{what}");
    }
    // Those counted against the code like wrong codes: it is cancelled.
    assert_eq!(daemon.auth.report().0.unwrap().outcome.as_deref(), Some("tooManyWrongCodes"));
    // A request that is not JSON, or lacks a field, is malformed.
    let (status, reply) = daemon.post("/v1/pair", &json!({ "code": code })).await;
    assert_eq!((status, kind(&reply)), (400, "bad_request"));
    assert!(daemon.files.read_phones().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_signature_cannot_be_replayed() {
    let daemon = Daemon::start(quick());
    let phone = Phone::new("Phone");
    daemon.pair(&phone).await;

    let (_, challenge) = daemon.post("/v1/auth/challenge", &json!({})).await;
    assert_eq!(challenge["expiresIn"], 60);
    let challenge = challenge["challenge"].as_str().unwrap();
    let signed = phone.session_request(&daemon.fingerprint, challenge);
    let (status, reply) = daemon.post("/v1/auth/session", &signed).await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["expiresIn"], 900);
    // The very same request again: its challenge is spent.
    let (status, reply) = daemon.post("/v1/auth/session", &signed).await;
    assert_eq!((status, kind(&reply)), (401, "unauthorized"));

    // That signature under a fresh challenge.
    let (_, fresh) = daemon.post("/v1/auth/challenge", &json!({})).await;
    let mut replayed = signed.clone();
    replayed["challenge"] = fresh["challenge"].clone();
    let (status, reply) = daemon.post("/v1/auth/session", &replayed).await;
    assert_eq!((status, kind(&reply)), (401, "unauthorized"));
    // A wrong signature spends the challenge too: no second try at it.
    let honest = phone.session_request(&daemon.fingerprint, fresh["challenge"].as_str().unwrap());
    let (status, _) = daemon.post("/v1/auth/session", &honest).await;
    assert_eq!(status, 401);

    // A challenge the daemon never gave, and one signed for another Mac.
    let made_up = tempest_core::companion::store::base64_encode(&[7u8; 32]);
    let (status, _) = daemon
        .post("/v1/auth/session", &phone.session_request(&daemon.fingerprint, &made_up))
        .await;
    assert_eq!(status, 401);
    let (_, fresh) = daemon.post("/v1/auth/challenge", &json!({})).await;
    let elsewhere = phone.session_request(&"22".repeat(32), fresh["challenge"].as_str().unwrap());
    let (status, _) = daemon.post("/v1/auth/session", &elsewhere).await;
    assert_eq!(status, 401);
    // A pairing signature is not a session signature.
    let (_, fresh) = daemon.post("/v1/auth/challenge", &json!({})).await;
    let fresh = fresh["challenge"].as_str().unwrap();
    let crossed = json!({
        "phoneId": phone.id,
        "challenge": fresh,
        "signature": phone.sign(&pair_message(&daemon.fingerprint, fresh, &phone.public_key)),
    });
    assert_eq!(daemon.post("/v1/auth/session", &crossed).await.0, 401);
    assert_eq!(daemon.auth.sessions(), 1, "only the honest one opened");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_challenge_and_a_session_run_out() {
    let limits = Limits {
        challenge: Duration::from_millis(80),
        session: Duration::from_millis(350),
        challenges: 3,
        ..quick()
    };
    let daemon = Daemon::start(limits);
    let phone = Phone::new("Phone");
    daemon.pair(&phone).await;

    let (_, challenge) = daemon.post("/v1/auth/challenge", &json!({})).await;
    let signed =
        phone.session_request(&daemon.fingerprint, challenge["challenge"].as_str().unwrap());
    tokio::time::sleep(Duration::from_millis(120)).await;
    let (status, reply) = daemon.post("/v1/auth/session", &signed).await;
    assert_eq!((status, kind(&reply)), (401, "unauthorized"), "too old");

    // Only so many challenges wait at once.
    for _ in 0..3 {
        assert_eq!(daemon.post("/v1/auth/challenge", &json!({})).await.0, 200);
    }
    let (status, reply) = daemon.post("/v1/auth/challenge", &json!({})).await;
    assert_eq!((status, kind(&reply)), (503, "too_busy"));
    tokio::time::sleep(Duration::from_millis(120)).await;

    // A session ends when its time is up, and its stream with it.
    let token = daemon.session(&phone).await.unwrap();
    let mut socket = daemon.events("", Some(&token)).await.unwrap();
    assert_eq!(daemon.get("/v1/agents", Some(&token)).await.0, LET_IN);
    let closed = until_closed(&mut socket).await;
    assert_eq!(closed, Some(4401));
    let (status, reply) = daemon.get("/v1/agents", Some(&token)).await;
    assert_eq!((status, kind(&reply)), (401, "unauthorized"));
    assert!(daemon.events("", Some(&token)).await.is_err());
}

/// Read until the daemon closes the stream; its close code.
async fn until_closed(socket: &mut common::Socket) -> Option<u16> {
    let reading = async {
        while let Some(message) = socket.next().await {
            if let Ok(Message::Close(frame)) = message {
                return frame.map(|frame| u16::from(frame.code));
            }
        }
        None
    };
    tokio::time::timeout(Duration::from_secs(10), reading).await.expect("the stream is closed")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_signature_from_another_key_and_an_unpaired_client_are_refused() {
    let daemon = Daemon::start(quick());
    let phone = Phone::new("Phone");
    daemon.pair(&phone).await;

    // Another key, claiming to be the paired phone.
    let impostor = Phone::new("Impostor");
    let (_, challenge) = daemon.post("/v1/auth/challenge", &json!({})).await;
    let challenge = challenge["challenge"].as_str().unwrap();
    let mut forged = impostor.session_request(&daemon.fingerprint, challenge);
    forged["phoneId"] = json!(phone.id);
    forged["signature"] = json!(impostor.sign(&tempest_core::companion::store::auth_message(
        &daemon.fingerprint,
        &phone.id,
        challenge
    )));
    let (status, reply) = daemon.post("/v1/auth/session", &forged).await;
    assert_eq!((status, kind(&reply)), (401, "unauthorized"));

    // A client that never paired, under its own name.
    let refused = daemon.session(&impostor).await.unwrap_err();
    assert_eq!((refused.0, kind(&refused.1)), (401, "not_paired"));
    assert_eq!(daemon.auth.sessions(), 0);

    // A phone someone wrote into phones.json by hand, under an id that
    // is not its key's, is not trusted.
    daemon
        .files
        .update_phones(|phones| {
            phones.push(tempest_core::companion::store::Phone {
                id: "f".repeat(32),
                name: "Planted".into(),
                public_key: impostor.public_key.clone(),
                paired_at: 1,
            })
        })
        .unwrap();
    assert!(!daemon.auth.phones().contains_key(&"f".repeat(32)));
    assert!(daemon.auth.phones().contains_key(&phone.id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removed_phone_is_cut_off_at_once() {
    let daemon = Daemon::start(quick());
    let phone = Phone::new("Lost");
    let other = Phone::new("Kept");
    daemon.pair(&phone).await;
    daemon.pair(&other).await;
    let token = daemon.session(&phone).await.unwrap();
    let others = daemon.session(&other).await.unwrap();
    let mut socket = daemon.events("", Some(&token)).await.unwrap();
    let mut others_socket = daemon.events("", Some(&others)).await.unwrap();
    assert_eq!(daemon.get("/v1/agents", Some(&token)).await.0, LET_IN);

    // Remove in Settings → Phone.
    assert!(daemon.files.remove_phone(&phone.id).unwrap());
    // The very next request is refused, with no wait for the daemon to
    // look at the file.
    let (status, reply) = daemon.get("/v1/agents", Some(&token)).await;
    assert_eq!((status, kind(&reply)), (401, "unauthorized"));
    // Its open stream is closed.
    assert_eq!(until_closed(&mut socket).await, Some(4401));
    // It cannot open another session.
    let refused = daemon.session(&phone).await.unwrap_err();
    assert_eq!((refused.0, kind(&refused.1)), (401, "not_paired"));
    assert!(daemon.events("", Some(&token)).await.is_err());

    // The other phone never noticed.
    assert_eq!(daemon.get("/v1/agents", Some(&others)).await.0, LET_IN);
    let quiet = tokio::time::timeout(Duration::from_millis(300), until_closed(&mut others_socket));
    assert!(quiet.await.is_err(), "its stream stays open");

    // A phones.json that cannot be understood pairs nobody.
    std::fs::write(daemon.files.phones(), b"{ nonsense").unwrap();
    assert_eq!(daemon.get("/v1/agents", Some(&others)).await.0, 401);
    assert!(daemon.session(&other).await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_notification_key_goes_to_paired_phones_and_nowhere_else() {
    let daemon = Daemon::start(quick());
    let phone = Phone::new("Paired");
    let paired = daemon.pair(&phone).await;
    let (_, challenge) = daemon.post("/v1/auth/challenge", &json!({})).await;
    let request =
        phone.session_request(&daemon.fingerprint, challenge["challenge"].as_str().unwrap());
    let (_, session) = daemon.post("/v1/auth/session", &request).await;
    let token = session["token"].as_str().unwrap();
    let (status, reply) = daemon.get("/v1/notifications/key", Some(token)).await;
    assert_eq!(status, 200, "{reply}");
    let key = reply["key"].as_str().unwrap();
    assert_eq!(base64_decode(key).unwrap().len(), 32);

    // Not in anything else a phone is told, before or after pairing.
    let mut told = vec![paired, session.clone(), challenge];
    for path in ["/v1/hello", "/v1/notifications", "/v1/notifications/log", "/v1/nothing"] {
        told.push(daemon.get(path, Some(token)).await.1);
        told.push(daemon.get(path, None).await.1);
    }
    told.push(daemon.say("/v1/notifications", token, json!({ "on": true })).await.1);
    told.push(daemon.get("/v1/notifications/key", None).await.1);
    for reply in &told {
        assert!(!reply.to_string().contains(key), "{reply}");
    }
    // Nor in a file but its own, which only its owner can read.
    for entry in std::fs::read_dir(daemon.files.dir()).unwrap() {
        let path = entry.unwrap().path();
        let holds = String::from_utf8_lossy(&std::fs::read(&path).unwrap()).contains(key);
        assert_eq!(holds, path.ends_with("notify-key.json"), "{}", path.display());
        if holds {
            assert!(is_private(&path).unwrap());
        }
    }
    // A phone that is removed gets no more of it.
    daemon.files.remove_phone(&phone.id).unwrap();
    assert_eq!(daemon.get("/v1/notifications/key", Some(token)).await.0, 401);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hello_keeps_the_version_from_strangers() {
    // Loopback is told (the app's update check reads it there), and so is
    // a phone with a session. What a stranger elsewhere gets is the same
    // reply with the version left empty.
    let daemon = Daemon::start(quick());
    let (_, hello) = daemon.get("/v1/hello", None).await;
    assert_eq!(hello["version"], env!("CARGO_PKG_VERSION"));
    let stranger = tempest_companion::server::hello(false, None);
    assert_eq!(stranger.version, "");
    assert_eq!(stranger.api_versions, ["v1"]);
    assert!(stranger.features.iter().any(|feature| feature == "pairing"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_fields_it_does_not_know_are_ignored() {
    // A newer phone may send more to this daemon, which must not mind.
    let daemon = Daemon::start(quick());
    let phone = Phone::new("Newer phone");
    let (_, code) = daemon.show_code();
    let mut request = phone.pair_request(&daemon.fingerprint, &code);
    request["notificationKey"] = json!("BHl2…");
    request["somethingElse"] = json!({ "nested": [1, 2, 3] });
    let ((status, reply), _) = tokio::join!(daemon.post("/v1/pair", &request), daemon.decide(true));
    assert_eq!(status, 200, "{reply}");
    let (_, challenge) = daemon.post("/v1/auth/challenge", &json!({ "future": true })).await;
    let mut signed =
        phone.session_request(&daemon.fingerprint, challenge["challenge"].as_str().unwrap());
    signed["notificationKey"] = json!("BHl2…");
    assert_eq!(daemon.post("/v1/auth/session", &signed).await.0, 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn it_refuses_to_listen_where_settings_did_not_choose() {
    let daemon = Daemon::start(quick());
    let chosen = [loopback(0)];
    // Every address of this machine that is not loopback, and "every
    // interface", with nothing but loopback chosen: refused before a
    // socket is made.
    let mut elsewhere: Vec<Target> = net::interfaces()
        .into_iter()
        .filter(|interface| !interface.loopback)
        .map(|interface| Target {
            address: (interface.address, 0).into(),
            network: Network::Local,
            interface: interface.name,
            index: interface.index,
        })
        .collect();
    elsewhere.push(Target { address: "0.0.0.0:0".parse().unwrap(), ..loopback(0) });
    for target in &elsewhere {
        let error = listen::open(&daemon.serving, target, &chosen).err().expect("refused");
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied, "{}", target.address);
    }
    // "Every interface" and a public address are refused even if a plan
    // were ever to name them.
    for never in ["0.0.0.0:0", "8.8.8.8:0", "[::]:0"] {
        let target = Target { address: never.parse().unwrap(), ..loopback(0) };
        let error = listen::open(&daemon.serving, &target, std::slice::from_ref(&target));
        assert_eq!(error.err().unwrap().kind(), std::io::ErrorKind::PermissionDenied, "{never}");
    }
    // With the defaults, the plan for this very machine is loopback alone.
    let plan = net::plan(&Settings::default(), &net::interfaces());
    assert_eq!(plan.len(), 1);
    assert!(plan[0].address.ip().is_loopback());
    // And nothing answers on this machine's other addresses at the
    // daemon's port. Probe every interface concurrently so unreachable
    // interfaces do not add up sequentially.
    let checks = elsewhere[..elsewhere.len() - 1].iter().map(|target| {
        let ip = target.address.ip();
        let port = daemon.port;
        async move {
            let reached = tokio::time::timeout(
                Duration::from_millis(400),
                tokio::net::TcpStream::connect((ip, port)),
            )
            .await;
            (ip, reached)
        }
    });
    for (ip, reached) in futures_util::future::join_all(checks).await {
        assert!(!matches!(reached, Ok(Ok(_))), "{ip} answers");
    }
}

/// With the local network chosen, the daemon listens on this machine's
/// private addresses too, and closing it there cuts what came in that
/// way. It really listens on the network for a moment, so it is run by
/// hand: `cargo test -p tempest-companion --test security -- --ignored`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "listens on the local network for a moment"]
async fn the_local_network_when_chosen() {
    let daemon = Daemon::start(quick());
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let mut listeners = listen::Listeners::new(daemon.serving.clone());
    let mut settings = Settings { port, local_network: true, ..Settings::default() };
    let report = listeners.follow(&settings, &net::interfaces());
    eprintln!("listening on {:?}, {} advertised", report, listeners.advertised());
    let local: Vec<&String> =
        report.listening.iter().filter(|address| !address.starts_with("127.")).collect();
    assert!(!local.is_empty(), "this machine has no private address to try");
    let reached = tokio::net::TcpStream::connect(local[0].as_str()).await;
    assert!(reached.is_ok(), "{} answers once chosen", local[0]);
    // Seen from there the caller is no longer on loopback: no version.
    settings.local_network = false;
    let report = listeners.follow(&settings, &net::interfaces());
    assert_eq!(report.listening, [format!("127.0.0.1:{port}")]);
    assert_eq!(listeners.advertised(), 0);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(tokio::net::TcpStream::connect(local[0].as_str()).await.is_err(), "closed again");
}

/// With a session, reading and answering get as far as herdr-core, and
/// what is malformed gets no further than the door.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_is_typed_must_say_which_request_and_which_run_it_is_for() {
    let daemon = Daemon::start(quick());
    let phone = Phone::new("phone");
    daemon.pair(&phone).await;
    let token = daemon.session(&phone).await.unwrap();
    for path in ["screen", "history"] {
        let (status, reply) = daemon.get(&format!("/v1/agents/a/{path}"), Some(&token)).await;
        assert_eq!((status, kind(&reply)), (LET_IN, "herdr_core_unavailable"), "{path}");
    }
    let epoch = daemon.hub.epoch().to_owned();
    for (path, more) in [
        ("send", json!({ "text": "hello" })),
        ("keys", json!({ "screen": "x", "key": "enter" })),
        ("interrupt", json!({})),
    ] {
        let path = format!("/v1/agents/a/{path}");
        let body = |id: &str, epoch: &str| {
            let mut body = more.clone();
            body["requestId"] = id.into();
            body["epoch"] = epoch.into();
            body
        };
        let (status, reply) = daemon.say(&path, &token, more.clone()).await;
        assert_eq!((status, kind(&reply)), (400, "bad_request"), "{path}");
        let (status, reply) = daemon.say(&path, &token, body("short", &epoch)).await;
        assert_eq!((status, kind(&reply)), (400, "bad_request"), "{path}");
        let (status, reply) = daemon.say(&path, &token, body("request-0", "old")).await;
        assert_eq!((status, kind(&reply)), (409, "epoch_changed"), "{path}");
        let id = format!("request{}", path.replace('/', "-"));
        let (status, reply) = daemon.say(&path, &token, body(&id, &epoch)).await;
        assert_eq!((status, kind(&reply)), (LET_IN, "herdr_core_unavailable"), "{path}");
    }
    // Only keys with a name: no bytes, and nothing else.
    for key in ["\u{1b}[A", "ctrl+d", "ctrlD", "a", "!", "enter enter", ""] {
        let body = json!({ "requestId": "request-9", "epoch": epoch, "screen": "x", "key": key });
        let (status, reply) = daemon.say("/v1/agents/a/keys", &token, body).await;
        assert_eq!((status, kind(&reply)), (400, "bad_request"), "{key:?}");
    }
}

// --- Live terminals (docs/companion-api.md, "Live terminals") ---
//
// These need a herdr-core, and are skipped when `hc` is not installed.

async fn rig() -> Option<common::Rig> {
    let rig = common::Rig::start(Default::default(), Duration::from_secs(15)).await;
    if rig.is_none() {
        eprintln!("skipped: hc is not installed");
    }
    rig
}

/// Wait a moment for something that must not happen.
async fn never(what: &str, happened: impl Fn() -> bool) {
    for _ in 0..10 {
        assert!(!happened(), "{what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_terminal_is_streamed_without_a_session() {
    let Some(rig) = rig().await else { return };
    rig.shell("shell-1", None);
    // It is there to be watched, by a phone with a session.
    drop(rig.watch("shell-1").await);
    for token in [None, Some("c29tZXRoaW5nIG1hZGUgdXA"), Some("")] {
        let refused = rig.daemon.stream("shell-1", token).await.unwrap_err();
        assert!(refused.contains("401"), "{refused}");
    }
    // Nor by a phone that was never paired, whatever it signs.
    let stranger = Phone::new("Stranger");
    assert!(rig.daemon.session(&stranger).await.is_err());
    // Nor under a session that has ended.
    assert!(rig.daemon.files.remove_phone(&rig.phone.id).unwrap());
    let refused = rig.daemon.stream("shell-1", Some(&rig.token)).await.unwrap_err();
    assert!(refused.contains("401"), "{refused}");
}

/// A shell is watched but never typed into, unless the Mac's user turned
/// "Allow typing into shells" on; and no longer, the moment it is off.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shell_takes_no_input_unless_the_mac_allows_it() {
    let Some(rig) = rig().await else { return };
    let address = rig.shell("shell-1", None);
    let desk = common::Desktop::attach(&rig.scratch.client, &address, 100, 30);
    let mut watch = rig.watch("shell-1").await;
    assert_eq!(watch.texts("input", 0)[0]["refused"], "shell_input_off");

    // Off, as it is at first: nothing is typed, however it is sent.
    for typed in
        [&b"touch pwned\r"[..], b"\r", b"x", b"\x1b[A", b"\x03", b"\x1b[200~touch pwned\x1b[201~\r"]
    {
        watch.refused(typed, "shell_input_off").await;
    }
    never("typed into a shell", || rig.in_repo("pwned") || desk.text().contains("pwned")).await;

    // The phone is told how things stand, and strangers are not.
    let (_, hello) = rig.daemon.get("/v1/hello", Some(&rig.token)).await;
    assert_eq!(hello["shellInput"], false);
    let (_, hello) = rig.daemon.get("/v1/hello", None).await;
    assert!(hello.get("shellInput").is_none(), "{hello}");

    // Nothing a phone can send turns it on.
    for (method, path, body) in [
        ("POST", "/v1/settings", json!({ "shellInput": true })),
        ("PUT", "/v1/settings", json!({ "shellInput": true })),
        ("POST", "/v1/hello", json!({ "shellInput": true })),
        ("PATCH", "/v1/hello", json!({ "shellInput": true })),
        ("POST", "/v1/terminals/shell-1/stream", json!({ "shellInput": true })),
        ("POST", "/v1/terminals/shell-1/input", json!({ "allow": true })),
        ("GET", "/v1/hello?shellInput=true", json!({})),
    ] {
        let (status, _) = rig.daemon.request(method, path, Some(&rig.token), Some(&body)).await;
        assert!(matches!(status, 200 | 404 | 405), "{method} {path}: {status}");
    }
    let path = "/v1/terminals/shell-1/stream?shellInput=true&allow=1";
    let mut asking = rig.daemon.socket(path, Some(&rig.token)).await.unwrap();
    asking
        .send(Message::Text(r#"{"type":"input","refused":null,"shellInput":true}"#.into()))
        .await
        .unwrap();
    asking.send(Message::Binary(b"touch pwned\r".to_vec().into())).await.unwrap();
    assert!(!rig.daemon.files.read_settings().shell_input);
    assert!(!rig.daemon.files.settings().exists(), "the daemon never writes it");
    watch.refused(b"touch pwned\r", "shell_input_off").await;
    never("typed into a shell", || rig.in_repo("pwned")).await;
    drop(asking);

    // The Mac's user turns it on: now a paired phone types there.
    rig.daemon.allow_shells(true);
    let (_, hello) = rig.daemon.get("/v1/hello", Some(&rig.token)).await;
    assert_eq!(hello["shellInput"], true);
    let from = watch.said.len();
    watch.type_bytes(b"touch allowed\r").await;
    common::wait("typed, once allowed", || rig.in_repo("allowed")).await;
    watch
        .until("told so", |watch| {
            watch.texts("input", from).iter().any(|said| said["refused"].is_null())
        })
        .await;
    // A second phone's stream, open through the change.
    let (_, others) = rig.another_phone("Other").await;
    let mut other = rig.watch_as("shell-1", &others).await;
    other.type_bytes(b"touch allowed-too\r").await;
    common::wait("typed by the other", || rig.in_repo("allowed-too")).await;

    // Off again: the very next thing typed is refused, on streams that
    // were open all along, with no wait for anything to notice.
    rig.daemon.allow_shells(false);
    watch.refused(b"touch pwned\r", "shell_input_off").await;
    other.refused(b"touch pwned\r", "shell_input_off").await;
    watch
        .until("told it is off", |watch| {
            watch.texts("input", 0).last().is_some_and(|said| said["refused"] == "shell_input_off")
        })
        .await;
    never("typed after it was turned off", || rig.in_repo("pwned")).await;
    // A file that cannot be read is off, too.
    rig.daemon.allow_shells(true);
    std::fs::write(rig.daemon.files.settings(), b"{ \"shellInput\": tru").unwrap();
    watch.refused(b"touch pwned\r", "shell_input_off").await;
    never("typed on a broken setting", || rig.in_repo("pwned")).await;
}

/// An agent is typed into; what would reach a shell through it is not,
/// and an agent that drops to a shell is refused from then on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_takes_typing_but_what_became_a_shell_does_not() {
    // With older ones, typing changes the terminal's size.
    if tempest_hc::skipped_for_old_hc([0, 1, 21]) {
        return;
    }
    let Some(rig) = rig().await else { return };
    let id = rig.launch().await;
    let address = rig.scratch.address_of(&id);
    let size = {
        let terminal = rig.scratch.client.get(&address).unwrap();
        (terminal.cols, terminal.rows)
    };
    let mut watch = rig.watch(&id).await;
    assert!(watch.texts("input", 0)[0]["refused"].is_null(), "{}", watch.shown());

    // Typing into an agent: a line, then the answer to its prompt.
    let from = watch.said.len();
    watch.type_bytes(b"ask\r").await;
    watch.until("its prompt", |watch| watch.output(from).contains("Do you want to run one?")).await;
    assert_eq!(rig.logged("line ask"), 1);
    watch.type_bytes(b"1").await;
    common::wait("answered", || rig.logged("yes one") == 1).await;
    let terminal = rig.scratch.client.get(&address).unwrap();
    assert_eq!((terminal.cols, terminal.rows), size, "typing left its size alone");
    common::wait("idle again", || rig.logged("line ask") == 1 && rig.log().len() >= 3).await;
    tokio::time::sleep(Duration::from_millis(400)).await;

    // A shell command, with its Enter, in one frame: the text is typed,
    // the prompt is seen to be in `!` mode, and the Enter is not.
    let before = rig.log().len();
    watch.refused(b"!touch pwned\r", "shell_input_off").await;
    // Nor anything else while it is in that mode, however Enter is spelled.
    for typed in
        [&b"\r"[..], b"\n", b"x", b"\x1b[13u", b"\x1b[27;1;13~", b"\x1bOM", b"\x1b[A", b"\t"]
    {
        watch.refused(typed, "shell_input_off").await;
    }
    never("run by the agent's shell", || rig.in_repo("pwned") || rig.log().len() != before).await;
    // Backspace leaves the mode, and then it is an agent again.
    watch.type_bytes(&[0x7f; 12]).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !rig.screen(&id).await["inputRefused"].is_null() {
        assert!(std::time::Instant::now() < deadline, "still in ! mode");
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    let from = watch.said.len();
    watch.type_bytes(b"lines\r").await;
    watch.until("typed into again", |watch| watch.output(from).contains("row 60")).await;
    assert_eq!(rig.logged("line lines"), 1, "{:?}", rig.log());
    assert!(!rig.log().iter().any(|line| line.contains("pwned")), "{:?}", rig.log());

    // The keys that open an editor over an agent.
    for typed in [&b"\x07"[..], b"\x18", b"\x1b[103;5u", b"hello\x07", b"\x1b[27;5;120~"] {
        watch.refused(typed, "shell_input_off").await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let shown = rig.screen(&id).await;
    assert!(!shown["text"].as_str().unwrap().contains("hello"), "{shown:#}");

    // The agent drops to a shell, mid-stream. It is still labelled an
    // agent and still running; the next thing typed is refused.
    watch.type_bytes(b"become-a-shell\r").await;
    watch
        .until("told it became a shell", |watch| {
            watch.texts("input", 0).last().is_some_and(|said| said["refused"] == "shell_input_off")
        })
        .await;
    for typed in [&b"touch pwned\r"[..], b"x", b"\r", b"\x03", b"\x1b"] {
        watch.refused(typed, "shell_input_off").await;
    }
    never("typed into what became a shell", || rig.in_repo("pwned")).await;
    // A stream opened now says so from the start.
    let fresh = rig.watch(&id).await;
    assert_eq!(fresh.texts("input", 0)[0]["refused"], "shell_input_off");
    drop(fresh);

    // The typed endpoints obey the same switch: refused while it is off,
    async fn send(rig: &common::Rig, id: &str, request: &str, text: &str) -> (u16, Value) {
        let body = json!({ "requestId": request, "epoch": rig.hub.epoch(), "text": text });
        rig.daemon.say(&format!("/v1/agents/{id}/send"), &rig.token, body).await
    }
    let (status, reply) = send(&rig, &id, "request-off-1", "touch pwned").await;
    assert_eq!((status, kind(&reply)), (403, "shell_input_off"));
    // taken once the Mac's user allows typing into shells,
    rig.daemon.allow_shells(true);
    assert!(rig.screen(&id).await["inputRefused"].is_null());
    watch.type_bytes(b"touch streamed\r").await;
    common::wait("typed into the shell, once allowed", || rig.in_repo("streamed")).await;
    let (status, reply) = send(&rig, &id, "request-on-1", "touch sent").await;
    assert_eq!(status, 200, "{reply}");
    common::wait("sent to the shell, once allowed", || rig.in_repo("sent")).await;
    // and refused again when they do not.
    rig.daemon.allow_shells(false);
    let (status, reply) = send(&rig, &id, "request-off-2", "touch pwned").await;
    assert_eq!((status, kind(&reply)), (403, "shell_input_off"));
    watch.refused(b"touch pwned\r", "shell_input_off").await;
    assert_eq!(rig.screen(&id).await["inputRefused"], "shell_input_off");
    never("typed after it was turned off", || rig.in_repo("pwned")).await;
}

/// The screen says whether an agent's prompt is in `!` mode, and a long
/// draft may not all be on it: Enter is refused after one with a `!` in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_draft_too_long_to_see_is_not_submitted_with_a_bang_in_it() {
    let Some(rig) = rig().await else { return };
    let id = rig.launch().await;
    let mut watch = rig.watch(&id).await;
    // An ordinary line with a `!` in it is typed and submitted.
    watch.type_bytes(b"well done!\r").await;
    common::wait("typed", || rig.logged("line well done!") == 1).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    // A long one is typed, but not submitted, however Enter is sent.
    let before = rig.log().len();
    let mut long = b"say ".to_vec();
    long.extend_from_slice(&[b'y'; 300]);
    long.extend_from_slice(b" !touch pwned");
    watch.type_bytes(&long).await;
    for enter in [&b"\r"[..], b"\n", b"\x1b[13u"] {
        watch.refused(enter, "shell_input_off").await;
    }
    never("submitted unseen", || rig.log().len() != before || rig.in_repo("pwned")).await;
    // Ctrl-C clears it, and what is typed next is submitted.
    watch.type_bytes(b"\x03").await;
    watch.type_bytes(b"after\r").await;
    common::wait("typed after Ctrl-C", || rig.logged("line after") == 1).await;
    assert!(!rig.in_repo("pwned"));
    // Nor is a frame of more lines than can each be looked at typed at
    // all: that is a message, for `send`.
    let lines = b"line\r".repeat(17);
    watch.refused(&lines, "multiline_unsafe").await;
}

/// A stream lives no longer than its phone's pairing or its session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removed_phones_stream_is_closed() {
    let limits = Limits { session: Duration::from_secs(6), ..quick() };
    let rig = common::Rig::with(limits, Default::default(), Duration::from_secs(15)).await;
    let Some(rig) = rig else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let address = rig.shell("shell-1", None);
    let desk = common::Desktop::attach(&rig.scratch.client, &address, 100, 30);
    rig.daemon.allow_shells(true);
    let (other, others) = rig.another_phone("Kept").await;
    let mut lost = rig.watch("shell-1").await;
    let mut kept = rig.watch_as("shell-1", &others).await;

    // Remove in Settings → Phone: its stream is closed, and says why.
    let opened = std::time::Instant::now();
    assert!(rig.daemon.files.remove_phone(&rig.phone.id).unwrap());
    lost.until("closed", common::Watch::closed).await;
    assert_eq!(lost.said.last(), Some(&common::Said::Closed(Some(4401))));
    assert!(opened.elapsed() < Duration::from_secs(2), "at once, not when its session ran out");
    // What it sends after that goes nowhere, and it opens no other.
    let _ = lost.socket.send(Message::Binary(b"touch pwned\r".to_vec().into())).await;
    assert!(rig.daemon.stream("shell-1", Some(&rig.token)).await.is_err());
    never("typed by a removed phone", || rig.in_repo("pwned")).await;

    // The other phone's stream goes on, and types.
    let from = kept.said.len();
    desk.attachment.write(b"echo still-$((1+1))\r");
    kept.until("still watching", |watch| watch.output(from).contains("still-2")).await;
    kept.type_bytes(b"touch kept\r").await;
    common::wait("typed by the phone that is kept", || rig.in_repo("kept")).await;

    // Until its session runs out: closed the same way.
    kept.until("closed", common::Watch::closed).await;
    assert_eq!(kept.said.last(), Some(&common::Said::Closed(Some(4401))));
    assert!(rig.daemon.stream("shell-1", Some(&others)).await.is_err());
    // A new session opens a new stream.
    let token = rig.daemon.session(&other).await.unwrap();
    drop(rig.watch_as("shell-1", &token).await);
}
