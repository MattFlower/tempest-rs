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

use futures_util::{SinkExt, StreamExt};
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
use serde_json::{Value, json};
use tempest_companion::agents::Agents;
use tempest_companion::auth::{Auth, Limits};
use tempest_companion::hub::{self, CoreAddress, Hub};
use tempest_companion::listen::{self, Open, Serving};
use tempest_companion::net::{Network, Target};
use tempest_companion::notify::Notifier;
use tempest_companion::once::Once;
use tempest_companion::server::Companion;
use tempest_companion::start::{self, Programs, Starts};
use tempest_companion::stream::{self, Streams};
use tempest_companion::tls;
use tempest_control::service::{Caller, Control};
use tempest_control::types::{AgentKind, LaunchAgentParams};
use tempest_core::companion::Files;
use tempest_core::companion::store::{
    Decision, Offer, auth_message, base64_encode, pair_message, phone_id,
};
use tempest_core::companion::tls::{pinned_client, server_name};
use tempest_core::config::Paths;
use tempest_hc::{AttachSink, Attachment, HcClient, ScratchCore, find_hc, labels};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

/// Does what the line it reads says, and writes every line and key it
/// gets to `<itself>.log`.
pub const AGENT: &str = r#"#!/bin/sh
log="$0.log"
status() { printf '\033]7501;state=%s:app=claude\033\\' "$1"; }
# One key, or nothing after a fifth of a second.
raw() {
  stty -icanon -echo -icrnl min 0 time 2
  k=$(dd bs=1 count=1 2>/dev/null | od -An -tx1 | tr -d ' \n')
  stty sane
  case "$k" in 1b) k=esc;; 0d) k=enter;; 79) k=y;; 31) k=1;; 32) k=2;; esac
  [ -n "$k" ] && echo "key $k" >> "$log"
}
menu() {
  # A dot that blinks, as Claude's does.
  if [ "$dot" = '⏺' ]; then dot=' '; else dot='⏺'; fi
  printf '\033[H\033[2J\033[38;5;174m%s\033[0m Running %s\r\n\r\n \033[1mDo you want to run %s?\033[0m\r\n \033[38;2;87;105;247m❯ 1. Yes\033[0m\r\n   2. No\r\n\r\n \033[2mesc to cancel\033[0m\r\n' "$dot" "$1" "$1"
}
ask() {
  status blocked:kind=permission
  while :; do
    menu "$1"; raw
    case "$k" in enter|1|y) echo "yes $1" >> "$log"; break;; esc|2) echo "no $1" >> "$log"; break;; esac
  done
  printf '\033[H\033[2J'
  status working
}
# A question whose colour changes and whose words do not.
hues() {
  hue=1
  status blocked:kind=permission
  while :; do
    printf '\033[H\033[2J\033[3%dmRun this?\033[0m\r\n ❯ 1. Yes\r\n   2. No\r\n' $hue; raw
    case "$k" in 1) echo "yes hues" >> "$log"; break;; esac
    hue=$((3 - hue))
  done
  printf '\033[H\033[2J'
}
# Ctrl-C clears the line, as in an agent, and does not end it.
trap '' INT
status idle
echo ready
while IFS= read -r line; do
  echo "line $line" >> "$log"
  status working
  sleep 0.05
  case "$line" in
    ask) ask one;;
    twice) ask one; ask two;;
    long) n=0; while [ $n -lt 2 ]; do raw; [ "$k" = esc ] && n=$((n + 1)); done;;
    lines) i=0; while [ $i -lt 60 ]; do i=$((i + 1)); printf '\033[3%dmrow %d\033[0m\n' $((i % 8)) $i; done;;
    hues) hues;;
    bang) printf '\033[H\033[2J! ';;
    trust) status idle; printf '\033[H\033[2J Trust this?\n › 1. Yes\n   2. No\n'; IFS= read -r x; echo "trusted $x" >> "$log";;
    become-a-shell) status idle; trap - INT; exec /bin/sh -i;;
    soon-a-shell) status idle; sleep 6; trap - INT; exec /bin/sh -i;;
    start-a-shell) status idle; (trap - INT; exec /bin/sh -i);;
    quit) exit 0;;
  esac
  echo "did $line"
  status idle
done
"#;

pub struct Daemon {
    pub files: Files,
    pub auth: Arc<Auth>,
    pub hub: Arc<Hub>,
    pub port: u16,
    pub fingerprint: String,
    pub serving: Arc<Serving>,
    pub starts: Arc<Starts>,
    pub notifier: Arc<Notifier>,
    pub paths: Paths,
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
        let config = serde_json::json!({
            "claudePath": agent,
            "claudeArgs": [],
            // Not in the user's own.
            "workspaceRoot": dir.path().canonicalize().unwrap().join("worktrees"),
        });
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
        Daemon::with(files, hub, core, limits, heartbeat, stream::Limits::default())
    }

    pub fn with(
        files: Files,
        hub: Arc<Hub>,
        core: CoreAddress,
        limits: Limits,
        heartbeat: Duration,
        streams: stream::Limits,
    ) -> Daemon {
        Daemon::waiting(files, hub, core, limits, heartbeat, streams, start::WAIT)
    }

    /// One that answers `working` after `start_wait`.
    pub fn waiting(
        files: Files,
        hub: Arc<Hub>,
        core: CoreAddress,
        limits: Limits,
        heartbeat: Duration,
        streams: stream::Limits,
        start_wait: Duration,
    ) -> Daemon {
        let none = |hub, paths| Notifier::new(hub, paths, None, Box::new(|| None));
        Daemon::telling(files, hub, core, limits, heartbeat, streams, start_wait, none)
    }

    /// One whose notifications go where `notifier` sends them.
    #[allow(clippy::too_many_arguments)]
    pub fn telling(
        files: Files,
        hub: Arc<Hub>,
        core: CoreAddress,
        limits: Limits,
        heartbeat: Duration,
        streams: stream::Limits,
        start_wait: Duration,
        notifier: impl FnOnce(Arc<Hub>, Paths) -> Arc<Notifier>,
    ) -> Daemon {
        let identity = tls::load_or_make(&files).unwrap();
        let auth = Arc::new(Auth::new(files.clone(), identity.fingerprint.clone(), limits));
        // Its files are in the data directory's `companion` folder.
        let paths = Paths::new(files.dir().parent().unwrap());
        let agents = Agents::new(hub.clone(), core.clone(), paths.clone());
        let session = core.socket.file_stem().unwrap().to_string_lossy().into_owned();
        let starts = Starts::new(
            hub.clone(),
            agents.clone(),
            paths.clone(),
            Programs::default(),
            session,
            start_wait,
        );
        let notifier = notifier(hub.clone(), paths.clone());
        let companion = Arc::new(Companion {
            hub: hub.clone(),
            auth: auth.clone(),
            streams: Streams::new(agents.clone(), core, streams),
            agents,
            asked: Once::default(),
            starts: starts.clone(),
            notifier: notifier.clone(),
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
            starts,
            notifier,
            paths,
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
        parse(&self.exchange(method, path, token, body).await)
    }

    /// What is answered, as it comes; nothing if the connection is closed first.
    async fn exchange(
        &self,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<&Value>,
    ) -> Vec<u8> {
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
        reply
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

    /// [`Self::say`], for a phone that may be cut off before it is answered.
    pub async fn try_say(&self, path: &str, token: &str, body: Value) -> Option<(u16, Value)> {
        let reply = self.exchange("POST", path, Some(token), Some(&body)).await;
        (!reply.is_empty()).then(|| parse(&reply))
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
        self.socket(&format!("/v1/events{query}"), token).await
    }

    /// A terminal's stream: `GET /v1/terminals/{id}/stream`.
    pub async fn stream(&self, id: &str, token: Option<&str>) -> Result<Socket, String> {
        self.socket(&format!("/v1/terminals/{id}/stream"), token).await
    }

    /// What "Allow typing into shells" in Settings → Phone does.
    pub fn allow_shells(&self, allow: bool) {
        let mut settings = self.files.read_settings();
        settings.shell_input = allow;
        self.files.write_settings(&settings).unwrap();
    }

    pub async fn socket(&self, path: &str, token: Option<&str>) -> Result<Socket, String> {
        let mut request =
            format!("wss://127.0.0.1:{}{path}", self.port).into_client_request().unwrap();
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
        self.notifier.stop();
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

/// One thing a terminal's stream said.
#[derive(Clone, Debug, PartialEq)]
pub enum Said {
    Text(Value),
    Bytes(Vec<u8>),
    /// The daemon closed it, with this code.
    Closed(Option<u16>),
}

/// A phone watching a terminal: everything its stream has said, in order.
pub struct Watch {
    pub socket: Socket,
    pub said: Vec<Said>,
}

impl Watch {
    pub fn new(socket: Socket) -> Watch {
        Watch { socket, said: Vec::new() }
    }

    /// Read one message, if one comes within `within`.
    pub async fn read(&mut self, within: Duration) -> bool {
        let said = match tokio::time::timeout(within, self.socket.next()).await {
            Err(_) => return false,
            Ok(Some(Ok(Message::Text(text)))) => Said::Text(serde_json::from_str(&text).unwrap()),
            Ok(Some(Ok(Message::Binary(bytes)))) => Said::Bytes(bytes.to_vec()),
            Ok(Some(Ok(Message::Close(frame)))) => {
                Said::Closed(frame.map(|frame| u16::from(frame.code)))
            }
            Ok(Some(Ok(_))) => return true,
            Ok(Some(Err(_)) | None) => Said::Closed(None),
        };
        if matches!(self.said.last(), Some(Said::Closed(_))) {
            return false;
        }
        self.said.push(said);
        true
    }

    /// Read until `wanted`, or fail after twenty seconds.
    #[track_caller]
    pub fn until<'a>(
        &'a mut self,
        what: &'a str,
        wanted: impl Fn(&Watch) -> bool + 'a,
    ) -> impl Future<Output = ()> + 'a {
        let caller = std::panic::Location::caller();
        async move {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !wanted(self) {
                assert!(
                    Instant::now() < deadline && !self.closed(),
                    "never {what} (at {caller}): {}",
                    self.shown()
                );
                self.read(Duration::from_millis(100)).await;
            }
        }
    }

    pub fn closed(&self) -> bool {
        matches!(self.said.last(), Some(Said::Closed(_)))
    }

    /// The text messages of this `kind`, from message `from` on.
    pub fn texts(&self, kind: &str, from: usize) -> Vec<&Value> {
        let said = self.said[from.min(self.said.len())..].iter();
        said.filter_map(|said| match said {
            Said::Text(value) if value["type"] == kind => Some(value),
            _ => None,
        })
        .collect()
    }

    /// The terminal's output from message `from` on.
    pub fn output(&self, from: usize) -> String {
        let mut bytes = Vec::new();
        for said in &self.said[from.min(self.said.len())..] {
            if let Said::Bytes(more) = said {
                bytes.extend_from_slice(more);
            }
        }
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// Everything said, short enough to read in a failure.
    pub fn shown(&self) -> String {
        let said = self.said.iter().map(|said| match said {
            Said::Bytes(bytes) => {
                let text = String::from_utf8_lossy(bytes);
                let end: String = text.chars().rev().take(120).collect();
                format!("bytes[{}] …{:?}", bytes.len(), end.chars().rev().collect::<String>())
            }
            other => format!("{other:?}"),
        });
        said.collect::<Vec<_>>().join("\n")
    }

    /// Type, as a phone's keyboard does.
    pub async fn type_bytes(&mut self, bytes: &[u8]) {
        self.socket.send(Message::Binary(bytes.to_vec().into())).await.unwrap();
    }

    /// Type, and wait until the daemon refuses it as `kind`.
    #[track_caller]
    pub fn refused<'a>(
        &'a mut self,
        bytes: &'a [u8],
        kind: &'a str,
    ) -> impl Future<Output = ()> + 'a {
        let caller = std::panic::Location::caller();
        async move {
            let from = self.said.len();
            self.type_bytes(bytes).await;
            let deadline = Instant::now() + Duration::from_secs(20);
            while self.texts("refused", from).is_empty() {
                assert!(
                    Instant::now() < deadline && !self.closed(),
                    "{bytes:?} was not refused (at {caller}): {}",
                    self.shown()
                );
                self.read(Duration::from_millis(100)).await;
            }
            assert_eq!(self.texts("refused", from)[0]["kind"], kind, "at {caller}");
        }
    }
}

/// A viewer standing in for the desktop's tab: it has a size of its own,
/// types, and keeps what it is sent.
pub struct Desktop {
    pub attachment: Attachment,
    seen: Arc<parking_lot::Mutex<(Vec<u8>, usize)>>,
}

/// The end of what a viewer was sent, and how much that was in all.
struct Seen(Arc<parking_lot::Mutex<(Vec<u8>, usize)>>);

impl AttachSink for Seen {
    fn data(&mut self, bytes: &[u8]) {
        let mut seen = self.0.lock();
        seen.1 += bytes.len();
        seen.0.extend_from_slice(bytes);
        if seen.0.len() > 2 * 1024 * 1024 {
            let keep = seen.0.len() - 1024 * 1024;
            seen.0.drain(..keep);
        }
    }

    fn closed(&mut self, _reason: Value) {}
}

impl Desktop {
    pub fn attach(client: &HcClient, address: &str, cols: u16, rows: u16) -> Desktop {
        let seen = Arc::new(parking_lot::Mutex::new((Vec::new(), 0)));
        let attachment =
            client.attach(address, cols, rows, 0, Box::new(Seen(seen.clone()))).unwrap();
        Desktop { attachment, seen }
    }

    /// What it was sent (the last megabyte or two of it).
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.seen.lock().0).into_owned()
    }

    /// Whether `text` is in the last few kilobytes it was sent.
    pub fn saw_lately(&self, text: &str) -> bool {
        let seen = self.seen.lock();
        let end = &seen.0[seen.0.len().saturating_sub(4096)..];
        String::from_utf8_lossy(end).contains(text)
    }

    /// How many bytes it has been sent.
    pub fn bytes(&self) -> usize {
        self.seen.lock().1
    }
}

/// A scratch herdr-core, a daemon following it, and a paired phone with a
/// session.
pub struct Rig {
    pub scratch: Scratch,
    pub daemon: Daemon,
    pub hub: Arc<Hub>,
    pub phone: Phone,
    pub token: String,
}

pub async fn wait(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "never: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

impl Rig {
    pub async fn start(streams: stream::Limits, heartbeat: Duration) -> Option<Rig> {
        let limits = Limits { approval: Duration::from_secs(10), ..Limits::default() };
        Rig::with(limits, streams, heartbeat).await
    }

    pub async fn with(limits: Limits, streams: stream::Limits, heartbeat: Duration) -> Option<Rig> {
        let scratch = Scratch::start(AGENT)?;
        let hub = Hub::new();
        let core = CoreAddress { socket: scratch.socket.clone() };
        hub::follow_core(hub.clone(), core.clone());
        hub::follow_worktrees(hub.clone(), scratch.paths(), Duration::from_millis(100));
        hub::follow_saved(hub.clone(), scratch.paths(), Duration::from_millis(250));
        let files = Files::of(&scratch.paths());
        let daemon = Daemon::with(files, hub.clone(), core, limits, heartbeat, streams);
        let phone = Phone::new("Sam's iPhone");
        daemon.pair(&phone).await;
        let token = daemon.session(&phone).await.unwrap();
        wait("the hub to connect", || hub.is_connected()).await;
        Some(Rig { scratch, daemon, hub, phone, token })
    }

    /// Another paired phone, with a session.
    pub async fn another_phone(&self, name: &str) -> (Phone, String) {
        let phone = Phone::new(name);
        self.daemon.pair(&phone).await;
        let token = self.daemon.session(&phone).await.unwrap();
        (phone, token)
    }

    /// A shell in a tab of Tempest's, 100 by 30, with `$ ` for a prompt.
    /// Its address. Kept: herdr-core replaces it with a shell if it is lost.
    pub fn shell(&self, id: &str, on: Option<&str>) -> String {
        let cwd = if on.is_some() { "/tmp".to_owned() } else { self.scratch.repo() };
        let worktree = if on.is_some() { "ssh://far/tmp".to_owned() } else { self.scratch.repo() };
        let mut run = json!({
            "argv": ["/bin/sh"],
            "cwd": cwd,
            "env": { "PS1": "$ ", "ENV": "" },
            "labels": {
                labels::OWNER: "1", labels::TERMINAL: id, labels::KIND: "shell",
                labels::WORKTREE: worktree,
            },
            "size": { "cols": 100, "rows": 30 },
            "keep": true,
            "no_parent": true,
        });
        if let Some(machine) = on {
            run["on"] = machine.into();
        }
        let started = self.scratch.client.call("terminal.run", run).unwrap();
        started["address"].as_str().unwrap().to_owned()
    }

    /// The stand-in agent in a new terminal, once it waits for a line.
    pub async fn launch(&self) -> String {
        let mut control = self.scratch.control();
        let params = LaunchAgentParams { agent: Some(AgentKind::Claude), ..Default::default() };
        let launched =
            tokio::task::spawn_blocking(move || control.launch(params).unwrap()).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let screen = self.screen(&launched.id).await;
            let text = screen["text"].as_str().unwrap_or_default();
            if text.contains("ready") && screen["inputRefused"].is_null() {
                return launched.id;
            }
            assert!(Instant::now() < deadline, "the agent never started: {screen:#}");
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }

    pub async fn screen(&self, id: &str) -> Value {
        self.daemon.get(&format!("/v1/agents/{id}/screen"), Some(&self.token)).await.1
    }

    /// Open a terminal's stream and read its first frames: the size, what
    /// typing would get, and the screen.
    pub async fn watch(&self, id: &str) -> Watch {
        self.watch_as(id, &self.token).await
    }

    pub async fn watch_as(&self, id: &str, token: &str) -> Watch {
        let socket = self.daemon.stream(id, Some(token)).await.expect("the stream opens");
        let mut watch = Watch::new(socket);
        watch
            .until("the first screen", |watch| {
                watch.said.len() >= 3 && matches!(watch.said.last(), Some(Said::Bytes(_)))
            })
            .await;
        watch
    }

    /// What the stand-in agent wrote down of what it was given.
    pub fn log(&self) -> Vec<String> {
        let log = self.scratch.dir.path().join("fake-agent.log");
        std::fs::read_to_string(log).unwrap_or_default().lines().map(str::to_owned).collect()
    }

    pub fn logged(&self, line: &str) -> usize {
        self.log().iter().filter(|logged| *logged == line).count()
    }

    pub fn in_repo(&self, file: &str) -> bool {
        std::path::Path::new(&self.scratch.repo()).join(file).exists()
    }
}
