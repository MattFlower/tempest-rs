//! Who is let in (docs/companion-api.md, "Security"): pairing a phone
//! with a one-time code and the user's say-so on the Mac, and after that
//! a short session for each signed challenge.
//!
//! Challenges, sessions and the pairing in progress live only here, in
//! memory. The paired phones are in `phones.json`, which the app also
//! writes (to remove one), so it is read again whenever it changes.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::net::IpAddr;
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use parking_lot::Mutex;
use ring::signature::{ECDSA_P256_SHA256_ASN1, UnparsedPublicKey};
use tempest_core::companion::Files;
use tempest_core::companion::store::{
    self, Decision, MAX_WRONG_CODES, Offer, PairingState, Phone, Seen, Stamp, WaitingPhone,
    auth_message, base64_decode, base64_encode, check_digits, clean_name, constant_time_eq, hex,
    pair_message, phone_id, random, sha256,
};
use tokio::sync::watch;

use crate::api::{ChallengeReply, PairReply, PairRequest, SessionReply, SessionRequest};
use crate::server::Failure;

/// How long things last, and how many there may be.
#[derive(Clone, Debug)]
pub struct Limits {
    /// How long a challenge can be answered.
    pub challenge: Duration,
    /// How long a session lasts. It is never extended.
    pub session: Duration,
    /// How long a phone waits for the Mac's user to allow it.
    pub approval: Duration,
    /// Wrong codes that cancel a pairing code.
    pub wrong_codes: u32,
    /// Challenges outstanding at once, over all callers.
    pub challenges: usize,
    /// Sessions one phone may hold at once; a further one ends its oldest.
    pub sessions_per_phone: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            challenge: Duration::from_secs(60),
            session: Duration::from_secs(15 * 60),
            approval: Duration::from_secs(120),
            wrong_codes: MAX_WRONG_CODES,
            challenges: 256,
            sessions_per_phone: 8,
        }
    }
}

/// A request that came with a live session.
#[derive(Clone, Debug)]
pub struct Granted {
    pub phone_id: String,
    /// When the session runs out.
    pub expires: Instant,
    /// Closes when the session is ended early: its phone was removed.
    pub ended: watch::Receiver<()>,
}

struct Session {
    phone_id: String,
    opened: Instant,
    expires: Instant,
    /// Dropped with the session, which is what tells its sockets.
    alive: watch::Sender<()>,
}

#[derive(Clone, Debug)]
enum Verdict {
    Paired(PairReply),
    Denied,
    TimedOut,
    Failed,
}

struct Waiting {
    phone: Phone,
    check: String,
    from: String,
    since_ms: u64,
    deadline: Instant,
    verdict: watch::Sender<Option<Verdict>>,
}

/// One pairing code, from when the app opens it until it is spent.
struct Run {
    offer: Offer,
    wrong: u32,
    last_wrong_from: Option<String>,
    waiting: Option<Waiting>,
    /// Other keys that came with the right code while one was waiting.
    others: u32,
    outcome: Option<&'static str>,
}

#[derive(Default)]
struct Inner {
    phones: Vec<Phone>,
    phones_stamp: Option<Stamp>,
    /// Outstanding challenges, with when each stops working.
    challenges: HashMap<[u8; 32], Instant>,
    challenge_order: VecDeque<[u8; 32]>,
    /// Sessions by the SHA-256 of their token.
    sessions: HashMap<[u8; 32], Session>,
    run: Option<Run>,
    /// Ids of codes that are spent, so that a `pairing.json` put back
    /// cannot open one again.
    spent: HashSet<String>,
    seen: Seen,
}

pub struct Auth {
    files: Files,
    fingerprint: String,
    limits: Limits,
    inner: Mutex<Inner>,
}

fn now_ms() -> u64 {
    tempest_core::time::now_ms()
}

fn refused(kind: &'static str, message: &str) -> Failure {
    let status = match kind {
        "pairing_closed" | "approval_denied" => StatusCode::FORBIDDEN,
        "approval_timeout" => StatusCode::REQUEST_TIMEOUT,
        "too_busy" => StatusCode::SERVICE_UNAVAILABLE,
        "bad_request" => StatusCode::BAD_REQUEST,
        "internal" => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::UNAUTHORIZED,
    };
    Failure(status, kind, message.to_owned())
}

/// One answer for every way pairing is not on offer, a wrong code among
/// them: a stranger must not learn from the reply that a code is open.
fn pairing_closed() -> Failure {
    refused(
        "pairing_closed",
        "No pairing code is open for this. Show a new one in Settings → Phone.",
    )
}

fn no_session() -> Failure {
    refused(
        "unauthorized",
        "Open a session first: POST /v1/auth/challenge, sign it, POST /v1/auth/session, then send the token as `Authorization: Bearer <token>`",
    )
}

/// The key's 65 bytes, if `text` is an uncompressed P-256 point in base64.
/// Whether the point is on the curve is checked by verifying with it.
fn public_key_bytes(text: &str) -> Option<Vec<u8>> {
    base64_decode(text).filter(|bytes| bytes.len() == 65 && bytes[0] == 4)
}

fn verifies(public_key: &[u8], message: &str, signature_base64: &str) -> bool {
    let Some(signature) = base64_decode(signature_base64) else {
        return false;
    };
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, public_key)
        .verify(message.as_bytes(), &signature)
        .is_ok()
}

impl Auth {
    pub fn new(files: Files, fingerprint: String, limits: Limits) -> Auth {
        let auth = Auth { files, fingerprint, limits, inner: Mutex::default() };
        // A code never outlives the daemon that was counting its wrong
        // tries: one left over from an earlier run is not opened again.
        auth.files.remove_offer();
        auth.reload_phones(&mut auth.inner.lock());
        auth
    }

    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// Read `phones.json` again if it changed, and end the sessions of
    /// any phone no longer in it. A file that cannot be understood pairs
    /// nobody.
    fn reload_phones(&self, inner: &mut Inner) {
        let stamp = store::stamp(&self.files.phones());
        if stamp == inner.phones_stamp {
            return;
        }
        inner.phones_stamp = stamp;
        // An entry whose id is not its key's id was not written by a
        // pairing, and is not trusted.
        inner.phones = self
            .files
            .read_phones()
            .unwrap_or_default()
            .into_iter()
            .filter(|phone| {
                public_key_bytes(&phone.public_key).is_some_and(|key| phone_id(&key) == phone.id)
            })
            .collect();
        let known: HashSet<&str> = inner.phones.iter().map(|phone| phone.id.as_str()).collect();
        inner.sessions.retain(|_, session| known.contains(session.phone_id.as_str()));
        inner.seen.retain(|id, _| known.contains(id.as_str()));
    }

    fn mark_seen(inner: &mut Inner, phone_id: &str) {
        // To the minute, so that `state.json` is not rewritten for every
        // request.
        let minute = now_ms() / 60_000 * 60_000;
        if inner.seen.get(phone_id) != Some(&minute) {
            inner.seen.insert(phone_id.to_owned(), minute);
        }
    }

    /// `POST /v1/auth/challenge`: a nonce that one session may be opened
    /// with.
    pub fn challenge(&self) -> Result<ChallengeReply, Failure> {
        let mut inner = self.inner.lock();
        let now = Instant::now();
        while let Some(oldest) = inner.challenge_order.front().copied() {
            let gone = inner.challenges.get(&oldest).is_none_or(|expires| *expires <= now);
            if !gone {
                break;
            }
            inner.challenge_order.pop_front();
            inner.challenges.remove(&oldest);
        }
        if inner.challenges.len() >= self.limits.challenges {
            return Err(refused("too_busy", "Too many challenges are waiting. Try again shortly."));
        }
        let nonce = random::<32>();
        inner.challenges.insert(nonce, now + self.limits.challenge);
        inner.challenge_order.push_back(nonce);
        Ok(ChallengeReply {
            challenge: base64_encode(&nonce),
            expires_in: self.limits.challenge.as_secs(),
        })
    }

    /// `POST /v1/auth/session`: a paired phone's signature over a
    /// challenge, for a session. The challenge is spent either way.
    pub fn open_session(&self, request: &SessionRequest) -> Result<SessionReply, Failure> {
        let bad = || {
            refused(
                "unauthorized",
                "The challenge is unknown, used or too old, or the signature is not this phone's.",
            )
        };
        let mut inner = self.inner.lock();
        let now = Instant::now();
        let nonce: [u8; 32] = base64_decode(&request.challenge)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or_else(bad)?;
        let expires = inner.challenges.remove(&nonce).ok_or_else(bad)?;
        if expires <= now {
            return Err(bad());
        }
        self.reload_phones(&mut inner);
        let Some(phone) = inner.phones.iter().find(|phone| phone.id == request.phone_id) else {
            return Err(refused(
                "not_paired",
                "This phone is not paired with this Mac. Pair it in Settings → Phone.",
            ));
        };
        let key = public_key_bytes(&phone.public_key).ok_or_else(bad)?;
        // Signed over our own spelling of the challenge, which is the one
        // that was given out.
        let message = auth_message(&self.fingerprint, &phone.id, &base64_encode(&nonce));
        if !verifies(&key, &message, &request.signature) {
            return Err(bad());
        }
        let phone_id = phone.id.clone();
        // One more than a phone may hold ends its oldest.
        let mut held: Vec<([u8; 32], Instant)> = inner
            .sessions
            .iter()
            .filter(|(_, session)| session.phone_id == phone_id)
            .map(|(key, session)| (*key, session.opened))
            .collect();
        held.sort_by_key(|(_, opened)| *opened);
        while held.len() >= self.limits.sessions_per_phone {
            inner.sessions.remove(&held.remove(0).0);
        }
        let token = URL_SAFE_NO_PAD.encode(random::<32>());
        let (alive, _) = watch::channel(());
        inner.sessions.insert(
            sha256(token.as_bytes()),
            Session {
                phone_id: phone_id.clone(),
                opened: now,
                expires: now + self.limits.session,
                alive,
            },
        );
        Self::mark_seen(&mut inner, &phone_id);
        Ok(SessionReply { token, expires_in: self.limits.session.as_secs() })
    }

    /// The session a request carries, if it is still good.
    pub fn authorize(&self, headers: &HeaderMap) -> Result<Granted, Failure> {
        let token = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .map(str::trim)
            .ok_or_else(no_session)?;
        let key = sha256(token.as_bytes());
        let mut inner = self.inner.lock();
        // A phone removed a moment ago is refused now, not at the next tick.
        self.reload_phones(&mut inner);
        let now = Instant::now();
        let Some(session) = inner.sessions.get(&key) else {
            return Err(no_session());
        };
        if session.expires <= now {
            inner.sessions.remove(&key);
            return Err(no_session());
        }
        let granted = Granted {
            phone_id: session.phone_id.clone(),
            expires: session.expires,
            ended: session.alive.subscribe(),
        };
        Self::mark_seen(&mut inner, &granted.phone_id);
        Ok(granted)
    }

    /// End a pairing code: tell whoever waits, and make sure it cannot be
    /// used again.
    fn finish(&self, inner: &mut Inner, outcome: &'static str, verdict: Verdict) {
        let Some(run) = inner.run.as_mut() else {
            return;
        };
        run.outcome = Some(outcome);
        let waiting = run.waiting.take();
        let id = run.offer.id.clone();
        // Only this code's file: the app may already have shown another.
        // Spend and remove the offer before waking the waiter so the code is
        // already gone on disk by the time the HTTP response is sent.
        if self.files.read_offer().is_none_or(|offer| offer.id == id) {
            self.files.remove_offer();
        }
        inner.spent.insert(id);
        if let Some(waiting) = waiting {
            let _ = waiting.verdict.send(Some(verdict));
        }
    }

    /// Follow `pairing.json`: a new code starts a run, a deleted one
    /// cancels it, an old one expires.
    fn refresh_offer(&self, inner: &mut Inner) {
        let now = now_ms();
        match self.files.read_offer() {
            Some(offer) if inner.spent.contains(&offer.id) || !offer.is_sound(now) => {
                self.files.remove_offer();
            }
            Some(offer) => {
                if inner.run.as_ref().is_none_or(|run| run.offer != offer) {
                    // Whoever waited on the code this one replaces is
                    // turned away.
                    if inner.run.as_ref().is_some_and(|run| run.outcome.is_none()) {
                        let old = inner.run.as_mut().and_then(|run| run.waiting.take());
                        if let Some(waiting) = old {
                            let _ = waiting.verdict.send(Some(Verdict::Denied));
                        }
                        if let Some(run) = &inner.run {
                            let id = run.offer.id.clone();
                            inner.spent.insert(id);
                        }
                    }
                    inner.run = Some(Run {
                        offer,
                        wrong: 0,
                        last_wrong_from: None,
                        waiting: None,
                        others: 0,
                        outcome: None,
                    });
                }
            }
            None => {
                if inner.run.as_ref().is_some_and(|run| run.outcome.is_none()) {
                    self.finish(inner, "cancelled", Verdict::Denied);
                }
            }
        }
        let expired = inner.run.as_ref().is_some_and(|run| {
            run.outcome.is_none() && run.waiting.is_none() && now >= run.offer.ends_at()
        });
        if expired {
            self.finish(inner, "expired", Verdict::TimedOut);
        }
    }

    fn wrong(&self, inner: &mut Inner, from: IpAddr) {
        let Some(run) = inner.run.as_mut() else {
            return;
        };
        run.wrong += 1;
        run.last_wrong_from = Some(from.to_string());
        if run.wrong >= self.limits.wrong_codes {
            self.finish(inner, "tooManyWrongCodes", Verdict::Denied);
        }
    }

    /// `POST /v1/pair`. Checks the code and the phone's key, then waits
    /// for the Mac's user to allow or deny it.
    pub async fn pair(&self, request: PairRequest, from: IpAddr) -> Result<PairReply, Failure> {
        let mut verdict = {
            let mut inner = self.inner.lock();
            self.refresh_offer(&mut inner);
            let Some(run) = inner.run.as_ref().filter(|run| run.outcome.is_none()) else {
                return Err(pairing_closed());
            };
            let given = hex(&sha256(request.code.as_bytes()));
            if !constant_time_eq(given.as_bytes(), run.offer.code_hash.as_bytes()) {
                self.wrong(&mut inner, from);
                return Err(pairing_closed());
            }
            // The code is right. The key must be a real one, and the
            // phone must hold it.
            let key = public_key_bytes(&request.public_key);
            let proven = key.as_ref().is_some_and(|key| {
                let message = pair_message(&self.fingerprint, &request.code, &base64_encode(key));
                verifies(key, &message, &request.signature)
            });
            let Some(key) = key.filter(|_| proven) else {
                self.wrong(&mut inner, from);
                return Err(refused(
                    "bad_request",
                    "The public key is not a P-256 point, or the signature over the pairing message is not its own.",
                ));
            };
            let id = phone_id(&key);
            let run = inner.run.as_mut().expect("checked above");
            match &run.waiting {
                // The same phone asking again, after a dropped connection.
                Some(waiting) if waiting.phone.id == id => waiting.verdict.subscribe(),
                // Another phone has this code too. It is turned away, and
                // the Mac's user is told before they answer.
                Some(_) => {
                    run.others += 1;
                    return Err(pairing_closed());
                }
                None => {
                    let public_key = base64_encode(&key);
                    let (sender, receiver) = watch::channel(None);
                    run.waiting = Some(Waiting {
                        check: check_digits(&public_key),
                        phone: Phone {
                            id,
                            name: clean_name(&request.name),
                            public_key,
                            paired_at: 0,
                        },
                        from: from.to_string(),
                        since_ms: now_ms(),
                        deadline: Instant::now() + self.limits.approval,
                        verdict: sender,
                    });
                    receiver
                }
            }
        };
        // `tick` answers, the timeout included; the extra wait here only
        // covers a tick that never comes.
        let waited = tokio::time::timeout(
            self.limits.approval + Duration::from_secs(5),
            verdict.wait_for(Option::is_some),
        )
        .await;
        let verdict = match waited {
            Ok(Ok(verdict)) => verdict.clone().unwrap_or(Verdict::TimedOut),
            _ => Verdict::TimedOut,
        };
        match verdict {
            Verdict::Paired(reply) => Ok(reply),
            Verdict::Denied => {
                Err(refused("approval_denied", "Pairing was not allowed on the Mac."))
            }
            Verdict::TimedOut => Err(refused(
                "approval_timeout",
                "Nobody allowed this phone on the Mac in time. Show a new code in Settings → Phone.",
            )),
            Verdict::Failed => Err(refused("internal", "The Mac could not keep the pairing.")),
        }
    }

    /// Housekeeping, a few times a second: follow the files the app
    /// writes, answer a waiting phone, and forget what has run out.
    pub fn tick(&self) {
        let mut inner = self.inner.lock();
        self.reload_phones(&mut inner);
        self.refresh_offer(&mut inner);
        let waiting = inner
            .run
            .as_ref()
            .filter(|run| run.outcome.is_none())
            .and_then(|run| run.waiting.as_ref().map(|waiting| (run.offer.id.clone(), waiting)))
            .map(|(id, waiting)| (id, waiting.phone.clone(), waiting.deadline));
        match waiting {
            Some((id, phone, deadline)) => {
                let decision: Option<Decision> = self
                    .files
                    .read_decision()
                    .filter(|decision| decision.id == id && decision.phone_id == phone.id);
                match decision {
                    Some(decision) if decision.allow => {
                        let paired = Phone { paired_at: now_ms(), ..phone };
                        let kept = self.files.update_phones(|phones| {
                            phones.retain(|known| known.id != paired.id);
                            phones.push(paired.clone());
                        });
                        match kept {
                            Ok(()) => {
                                let reply = PairReply {
                                    phone_id: paired.id.clone(),
                                    paired_at: paired.paired_at,
                                };
                                self.finish(&mut inner, "paired", Verdict::Paired(reply));
                                self.reload_phones(&mut inner);
                            }
                            Err(_) => self.finish(&mut inner, "failed", Verdict::Failed),
                        }
                    }
                    Some(_) => self.finish(&mut inner, "denied", Verdict::Denied),
                    None if Instant::now() >= deadline => {
                        self.finish(&mut inner, "timedOut", Verdict::TimedOut);
                    }
                    None => {}
                }
            }
            // An answer with nobody waiting is not kept for later.
            None => self.files.remove_decision(),
        }
        let now = Instant::now();
        inner.sessions.retain(|_, session| session.expires > now);
        inner.challenges.retain(|_, expires| *expires > now);
        let Inner { challenges, challenge_order, .. } = &mut *inner;
        challenge_order.retain(|nonce| challenges.contains_key(nonce));
    }

    /// What `state.json` says about pairing and the phones.
    pub fn report(&self) -> (Option<PairingState>, Seen) {
        let inner = self.inner.lock();
        let pairing = inner.run.as_ref().map(|run| PairingState {
            id: run.offer.id.clone(),
            wrong_codes: run.wrong,
            limit: self.limits.wrong_codes,
            last_wrong_from: run.last_wrong_from.clone(),
            waiting: run.waiting.as_ref().map(|waiting| WaitingPhone {
                phone_id: waiting.phone.id.clone(),
                name: waiting.phone.name.clone(),
                check: waiting.check.clone(),
                from: waiting.from.clone(),
                since: waiting.since_ms,
            }),
            other_phones: run.others,
            outcome: run.outcome.map(str::to_owned),
        });
        (pairing, inner.seen.clone())
    }

    /// How many sessions are open (for tests and the log).
    pub fn sessions(&self) -> usize {
        self.inner.lock().sessions.len()
    }

    /// Phone ids by name, as paired now.
    pub fn phones(&self) -> BTreeMap<String, String> {
        let mut inner = self.inner.lock();
        self.reload_phones(&mut inner);
        inner.phones.iter().map(|phone| (phone.id.clone(), phone.name.clone())).collect()
    }
}
