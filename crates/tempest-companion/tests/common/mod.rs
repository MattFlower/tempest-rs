//! A daemon on a scratch folder and a loopback port, and a phone to talk
//! to it: real TLS pinned to the daemon's certificate, a real P-256 key,
//! and the same pairing and session exchange a phone makes. There is no
//! other way in, for tests either.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
use serde_json::{Value, json};
use tempest_companion::agents::Agents;
use tempest_companion::auth::{Auth, Limits};
use tempest_companion::hub::{CoreAddress, Hub};
use tempest_companion::listen::{self, Open, Serving};
use tempest_companion::net::{Network, Target};
use tempest_companion::once::Once;
use tempest_companion::server::Companion;
use tempest_companion::tls;
use tempest_control::service::{Caller, Control};
use tempest_core::companion::Files;
use tempest_core::companion::store::{
    Decision, Offer, auth_message, base64_encode, pair_message, phone_id,
};
use tempest_core::companion::tls::{pinned_client, server_name};
use tempest_core::config::Paths;
use tempest_hc::{HcClient, ScratchCore, find_hc, labels};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

pub struct Daemon {
    pub files: Files,
    pub auth: Arc<Auth>,
    pub hub: Arc<Hub>,
    pub port: u16,
    pub fingerprint: String,
    pub serving: Arc<Serving>,
    stop: Arc<AtomicBool>,
    _open: Open,
    _dir: Option<tempfile::TempDir>,
}

/// A scratch herdr-core with a data directory, a repository, and a
/// stand-in for Claude.
pub struct Scratch {
    pub socket: PathBuf,
    pub client: HcClient,
    pub _core: ScratchCore,
    pub dir: tempfile::TempDir,
}

impl Scratch {
    pub fn start(agent_script: &str) -> Option<Scratch> {
        let hc = find_hc(&std::env::var("PATH").unwrap_or_default())?;
        let dir = tempfile::Builder::new().prefix("tq").tempdir_in("/tmp").unwrap();
        let session = dir.path().file_name().unwrap().to_string_lossy().replace('.', "");
        let core = ScratchCore::start(&hc, &session, dir.path()).unwrap();
        let socket = core.socket();
        let client = core.connect().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let agent = dir.path().join("fake-agent");
        std::fs::write(&agent, agent_script).unwrap();
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = serde_json::json!({ "claudePath": agent, "claudeArgs": [] });
        std::fs::write(data.join("config.json"), config.to_string()).unwrap();
        let repo = dir.path().join("app");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let done =
                std::process::Command::new("git").args(args).current_dir(&repo).output().unwrap();
            assert!(done.status.success(), "git {args:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "first",
        ]);
        let scratch = Scratch { socket, client, _core: core, dir };
        scratch.control().manager().add_repo(&scratch.repo()).unwrap();
        Some(scratch)
    }

    pub fn repo(&self) -> String {
        self.dir.path().join("app").canonicalize().unwrap().to_string_lossy().into_owned()
    }

    pub fn paths(&self) -> Paths {
        Paths::new(self.dir.path().join("data"))
    }

    pub fn control(&self) -> Control {
        let caller = Caller { cwd: self.repo(), ..Default::default() };
        let client = HcClient::connect_socket(&self.socket).unwrap();
        Control::new(client, self.paths(), caller)
    }

    pub fn address_of(&self, agent: &str) -> String {
        let wanted = BTreeMap::from([(labels::TERMINAL.to_owned(), agent.to_owned())]);
        self.client.list_all(&wanted).unwrap().remove(0).address
    }
}

pub fn loopback(port: u16) -> Target {
    Target {
        address: format!("127.0.0.1:{port}").parse().unwrap(),
        network: Network::Loopback,
        interface: "lo0".into(),
        index: 0,
    }
}

impl Daemon {
    /// A daemon with no herdr-core behind it: enough for everything about
    /// who is let in. A request that gets past the door answers 503.
    pub fn start(limits: Limits) -> Daemon {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::of(&Paths::new(dir.path()));
        let core = CoreAddress { socket: dir.path().join("no.sock") };
        let mut daemon = Daemon::on(files, Hub::new(), core, limits, Duration::from_secs(15));
        daemon._dir = Some(dir);
        daemon
    }

    pub fn on(
        files: Files,
        hub: Arc<Hub>,
        core: CoreAddress,
        limits: Limits,
        heartbeat: Duration,
    ) -> Daemon {
        let identity = tls::load_or_make(&files).unwrap();
        let auth = Arc::new(Auth::new(files.clone(), identity.fingerprint.clone(), limits));
        // Its files are in the data directory's `companion` folder.
        let paths = Paths::new(files.dir().parent().unwrap());
        let companion = Arc::new(Companion {
            hub: hub.clone(),
            auth: auth.clone(),
            agents: Agents::new(hub.clone(), core, paths),
            asked: Once::default(),
            heartbeat,
        });
        let serving = Serving::new(companion, identity.config, tokio::runtime::Handle::current());
        let target = loopback(0);
        let open = listen::open(&serving, &target, std::slice::from_ref(&target)).unwrap();
        // The daemon's housekeeping, faster.
        let stop = Arc::new(AtomicBool::new(false));
        std::thread::spawn({
            let (auth, stop) = (auth.clone(), stop.clone());
            move || {
                while !stop.load(Ordering::Relaxed) {
                    auth.tick();
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        });
        Daemon {
            files,
            auth,
            hub,
            port: open.address.port(),
            fingerprint: identity.fingerprint,
            serving,
            stop,
            _open: open,
            _dir: None,
        }
    }

    /// What Settings → Phone does to show a QR code: the code is returned,
    /// its hash is in `pairing.json`.
    pub fn show_code(&self) -> (Offer, String) {
        let (offer, code) = Offer::new(tempest_core::time::now_ms());
        self.files.write_offer(&offer).unwrap();
        (offer, code)
    }

    /// What Allow or Deny in Settings → Phone does, once a phone waits.
    pub async fn decide(&self, allow: bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let (Some(pairing), _) = self.auth.report()
                && let Some(waiting) = &pairing.waiting
            {
                self.files
                    .write_decision(&Decision {
                        id: pairing.id.clone(),
                        phone_id: waiting.phone_id.clone(),
                        allow,
                    })
                    .unwrap();
                return serde_json::to_value(&pairing).unwrap();
            }
            assert!(Instant::now() < deadline, "no phone came to be allowed");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    pub async fn connect(&self) -> TlsStream<tokio::net::TcpStream> {
        connect(self.port, &self.fingerprint)
            .await
            .expect("the daemon's certificate is the pinned one")
    }

    /// One request over pinned TLS: the status and the JSON body.
    pub async fn request(
        &self,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<&Value>,
    ) -> (u16, Value) {
        let mut stream = self.connect().await;
        let auth =
            token.map(|token| format!("Authorization: Bearer {token}\r\n")).unwrap_or_default();
        let body = body.map(Value::to_string).unwrap_or_default();
        let content = if body.is_empty() {
            String::new()
        } else {
            format!("Content-Type: application/json\r\nContent-Length: {}\r\n", body.len())
        };
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\n{auth}{content}Connection: close\r\n\r\n{body}"
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut reply = Vec::new();
        let _ = stream.read_to_end(&mut reply).await;
        parse(&reply)
    }

    pub async fn get(&self, path: &str, token: Option<&str>) -> (u16, Value) {
        self.request("GET", path, token, None).await
    }

    pub async fn post(&self, path: &str, body: &Value) -> (u16, Value) {
        self.request("POST", path, None, Some(body)).await
    }

    /// A post by a phone with a session.
    pub async fn say(&self, path: &str, token: &str, body: Value) -> (u16, Value) {
        self.request("POST", path, Some(token), Some(&body)).await
    }

    /// Pair `phone` with a fresh code, allowed on the Mac.
    pub async fn pair(&self, phone: &Phone) -> Value {
        let (_, code) = self.show_code();
        let request = phone.pair_request(&self.fingerprint, &code);
        let ((status, reply), _) = tokio::join!(self.post("/v1/pair", &request), self.decide(true));
        assert_eq!(status, 200, "{reply}");
        assert_eq!(reply["phoneId"], phone.id.as_str());
        reply
    }

    /// Open a session for `phone`: the token, or the refusal.
    pub async fn session(&self, phone: &Phone) -> Result<String, (u16, Value)> {
        let (status, challenge) = self.post("/v1/auth/challenge", &json!({})).await;
        assert_eq!(status, 200, "{challenge}");
        let request =
            phone.session_request(&self.fingerprint, challenge["challenge"].as_str().unwrap());
        match self.post("/v1/auth/session", &request).await {
            (200, reply) => Ok(reply["token"].as_str().unwrap().to_owned()),
            refused => Err(refused),
        }
    }

    pub async fn events(&self, query: &str, token: Option<&str>) -> Result<Socket, String> {
        let mut request = format!("wss://127.0.0.1:{}/v1/events{query}", self.port)
            .into_client_request()
            .unwrap();
        if let Some(token) = token {
            request
                .headers_mut()
                .insert("Authorization", format!("Bearer {token}").parse().unwrap());
        }
        tokio_tungstenite::client_async(request, self.connect().await)
            .await
            .map(|(socket, _)| socket)
            .map_err(|error| error.to_string())
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

pub type Socket = tokio_tungstenite::WebSocketStream<TlsStream<tokio::net::TcpStream>>;

/// TLS 1.3 to `127.0.0.1:port`, accepting only the certificate with
/// `fingerprint`, as a phone does.
pub async fn connect(
    port: u16,
    fingerprint: &str,
) -> std::io::Result<TlsStream<tokio::net::TcpStream>> {
    let tcp = tokio::net::TcpStream::connect((IpAddr::from([127, 0, 0, 1]), port)).await?;
    let connector = TlsConnector::from(pinned_client(fingerprint).unwrap());
    connector.connect(server_name(), tcp).await
}

fn parse(reply: &[u8]) -> (u16, Value) {
    let reply = String::from_utf8_lossy(reply);
    let status = reply.get(9..12).and_then(|status| status.parse().ok()).unwrap_or(0);
    let body = reply.split_once("\r\n\r\n").map(|(_, body)| body).unwrap_or_default();
    (status, serde_json::from_str(body).unwrap_or(Value::Null))
}

/// A phone: a P-256 key that never leaves it.
pub struct Phone {
    key: EcdsaKeyPair,
    pub name: String,
    /// The uncompressed point, in base64.
    pub public_key: String,
    pub id: String,
}

impl Phone {
    pub fn new(name: &str) -> Phone {
        let rng = SystemRandom::new();
        let document = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
        let key =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, document.as_ref(), &rng)
                .unwrap();
        let point = key.public_key().as_ref().to_vec();
        Phone { key, name: name.into(), public_key: base64_encode(&point), id: phone_id(&point) }
    }

    /// ECDSA P-256 over SHA-256 of `message`, DER, in base64: what the
    /// Secure Enclave gives.
    pub fn sign(&self, message: &str) -> String {
        let signature = self.key.sign(&SystemRandom::new(), message.as_bytes()).unwrap();
        base64_encode(signature.as_ref())
    }

    pub fn pair_request(&self, fingerprint: &str, code: &str) -> Value {
        json!({
            "code": code,
            "publicKey": self.public_key,
            "name": self.name,
            "signature": self.sign(&pair_message(fingerprint, code, &self.public_key)),
        })
    }

    pub fn session_request(&self, fingerprint: &str, challenge: &str) -> Value {
        json!({
            "phoneId": self.id,
            "challenge": challenge,
            "signature": self.sign(&auth_message(fingerprint, &self.id, challenge)),
        })
    }
}

pub fn kind(reply: &Value) -> &str {
    reply["error"]["kind"].as_str().unwrap_or("")
}
