//! Who is let in, over real TLS on loopback (docs/companion-api.md,
//! "Security"): pairing works, and a wrong code, an expired code, a
//! reused code, a removed phone, a replayed signature, a signature from
//! another key and an unpaired client are each refused. Nothing but
//! `hello` is given to a caller without a session.

mod common;

use std::time::Duration;

use common::{Daemon, Phone, kind, loopback};
use futures_util::StreamExt;
use serde_json::{Value, json};
use tempest_companion::auth::Limits;
use tempest_companion::listen;
use tempest_companion::net::{self, Network, Target};
use tempest_core::companion::store::{Offer, Settings, check_digits, pair_message};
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
            ("GET", "/v2/hello"),
            ("GET", "/v1/hello/"),
            ("GET", "/v1//agents"),
            ("GET", "/v1/agents?x=/v1/hello"),
        ] {
            let (status, reply) = daemon.request(method, path, token, None).await;
            assert_eq!((status, kind(&reply)), (401, "unauthorized"), "{method} {path}");
        }
        assert!(daemon.events("", token).await.is_err(), "the stream wants a session too");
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
async fn hello_keeps_the_version_from_strangers() {
    // Loopback is told (the app's update check reads it there), and so is
    // a phone with a session. What a stranger elsewhere gets is the same
    // reply with the version left empty.
    let daemon = Daemon::start(quick());
    let (_, hello) = daemon.get("/v1/hello", None).await;
    assert_eq!(hello["version"], env!("CARGO_PKG_VERSION"));
    let stranger = tempest_companion::server::hello(false);
    assert_eq!(stranger.version, "");
    assert_eq!(stranger.api_versions, ["v1"]);
    assert!(stranger.features.iter().any(|feature| feature == "pairing"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_fields_it_does_not_know_are_ignored() {
    // Where the notification key will go (mobile plan, session 11): a
    // newer phone may send it to this daemon, which must not mind.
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
    let mut settings = Settings { port, local_network: true, tailscale: false };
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
