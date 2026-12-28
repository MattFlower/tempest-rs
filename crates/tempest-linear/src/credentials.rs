//! What a sign-in to Linear or ptrack leaves, where it is kept, and keeping
//! it fresh.
//!
//! A sign-in is either OAuth tokens ("Connect with Linear") or a personal
//! API key pasted into Settings → Linear. It is kept as one Keychain item,
//! apart from agents' variables (so no agent is started with it), under a
//! service of this channel's own (`tempest-linear`, or `tempest3-dev-linear`
//! for a development build). With none kept, `LINEAR_API_KEY` in the
//! environment is used, which suits the command line on a machine without
//! the app.
//!
//! ptrack's is a server's address and one of its API keys, kept the same way in
//! an item and files of its own (`tempest-ptrack`, `ptrack-auth.lock`), or
//! `PTRACK_URL` and `PTRACK_API_KEY` in the environment. The two are kept
//! together so that nothing outside the Keychain says where the key is sent.
//!
//! Linear rotates refresh tokens: the first refresh with one makes it
//! useless. The app and every `tempest` process share the item, so a
//! refresh happens only under an exclusive lock on `linear-auth.lock` in the
//! data folder, after reading the item again: if another process refreshed
//! in the meantime its tokens are used rather than refreshing twice.

use std::fs::{self, OpenOptions};
use std::io;
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use tempest_core::config::{IssueTracker, Paths, write_atomic_private_under};
use tempest_core::secrets::{MacKeychain, SecretError, SecretStore};

use crate::http::Endpoints;
use crate::{Error, Result};
use crate::{oauth, ptrack};

/// The environment variable read when no sign-in is kept.
pub const API_KEY_VAR: &str = "LINEAR_API_KEY";

/// Refresh this long before a token runs out.
const REFRESH_MARGIN_SECS: u64 = 5 * 60;

pub(crate) fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// What is sent to say who is asking.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Credentials {
    /// From "Connect with Linear".
    #[serde(rename = "oauth", rename_all = "camelCase")]
    OAuth {
        access_token: String,
        refresh_token: String,
        /// When the access token runs out, in seconds since 1970.
        expires_at: u64,
        /// What Linear granted, space-separated.
        scope: String,
    },
    /// A personal API key.
    #[serde(rename = "apiKey", rename_all = "camelCase")]
    ApiKey { key: String },
    /// Claude Code in JSON mode using its Linear connector / MCP server.
    #[serde(rename = "claude", rename_all = "camelCase")]
    Claude {
        /// Optional custom MCP server name in Claude Code (e.g. `work-linear`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mcp_server: Option<String>,
    },
    /// An API key of a ptrack server.
    #[serde(rename = "ptrack", rename_all = "camelCase")]
    Ptrack {
        /// The server, in the form `tempest_core::issue::ptrack` keeps it.
        address: String,
        key: String,
        /// Whether the key could change issues when it was checked.
        can_write: bool,
    },
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Credentials::OAuth { expires_at, scope, .. } => f
                .debug_struct("OAuth")
                .field("expires_at", expires_at)
                .field("scope", scope)
                .finish_non_exhaustive(),
            Credentials::ApiKey { .. } => f.debug_struct("ApiKey").finish_non_exhaustive(),
            Credentials::Claude { mcp_server } => {
                f.debug_struct("Claude").field("mcp_server", mcp_server).finish()
            }
            Credentials::Ptrack { address, can_write, .. } => f
                .debug_struct("Ptrack")
                .field("address", address)
                .field("can_write", can_write)
                .finish_non_exhaustive(),
        }
    }
}

impl Credentials {
    /// The `Authorization` header: `Bearer <token>` for OAuth, the key as
    /// it is for an API key. Empty for [`Credentials::Claude`], which
    /// does not send HTTP requests to Linear directly.
    pub fn authorization(&self) -> String {
        match self {
            Credentials::OAuth { access_token, .. } => format!("Bearer {access_token}"),
            Credentials::ApiKey { key } | Credentials::Ptrack { key, .. } => key.clone(),
            Credentials::Claude { .. } => String::new(),
        }
    }

    /// The ptrack server these are for.
    pub fn server_address(&self) -> Option<&str> {
        match self {
            Credentials::Ptrack { address, .. } => Some(address),
            _ => None,
        }
    }

    /// Whether the access token runs out within `margin` seconds of `now`.
    pub fn expires_within(&self, now: u64, margin: u64) -> bool {
        matches!(self, Credentials::OAuth { expires_at, .. } if *expires_at <= now + margin)
    }

    /// Whether these credentials include write permission for updating Linear
    /// issue statuses. Personal API keys and Claude connectors carry whatever
    /// permissions the user granted them, so only read-only OAuth grants
    /// return `false`, and ptrack keys found to be read-only.
    pub fn has_write_scope(&self) -> bool {
        match self {
            Credentials::ApiKey { .. } | Credentials::Claude { .. } => true,
            Credentials::Ptrack { can_write, .. } => *can_write,
            Credentials::OAuth { scope, .. } => {
                scope.split(|c: char| c.is_whitespace() || c == ',').any(|s| s == "write")
            }
        }
    }
}

/// Who signed in, as the tracker named them when they did.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub name: String,
    #[serde(default)]
    pub email: String,
    /// The workspace, or the address of the ptrack server.
    pub organization: String,
    /// The workspace's part of Linear addresses (`linear.app/<urlKey>`).
    #[serde(default)]
    pub url_key: String,
}

/// The kept item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Saved {
    pub credentials: Credentials,
    pub account: Option<Account>,
}

/// How Tempest is connected to a tracker, for Settings and the command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Connection {
    NotConnected,
    /// Through "Connect with Linear".
    OAuth(Option<Account>),
    /// Through a key pasted into Settings.
    ApiKey(Option<Account>),
    /// Through Claude Code's Linear connector (JSON mode).
    Claude(Option<Account>),
    /// Through a key in the environment.
    Environment,
}

/// Where the sign-in is kept, and the lock refreshes take.
pub trait CredentialStore: Send + Sync {
    fn load(&self) -> Result<Option<Saved>>;
    fn save(&self, saved: &Saved) -> Result<()>;
    fn clear(&self) -> Result<()>;
    /// Hold this while reading, refreshing and saving.
    fn lock(&self) -> Result<Box<dyn Send>>;
    /// An opaque revision token that changes whenever credentials in this store
    /// are saved or cleared, even from another `Auth` instance or process.
    /// Returns `None` when revision tracking is unavailable and callers must
    /// not cache connection capabilities across calls.
    fn revision(&self) -> Option<String> {
        None
    }
}

/// The Keychain item, and its lock file in the data folder.
pub struct KeychainStore {
    tracker: IssueTracker,
    /// The Keychain account the sign-in is kept under.
    account: &'static str,
    rev_name: &'static str,
    keychain: MacKeychain,
    root_dir: PathBuf,
    lock_file: PathBuf,
    rev_file: PathBuf,
}

fn random_revision_token() -> String {
    let mut bytes = [0u8; 16];
    if SystemRandom::new().fill(&mut bytes).is_ok() {
        let mut hex = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            use std::fmt::Write;
            let _ = write!(&mut hex, "{b:02x}");
        }
        hex
    } else {
        now_secs().to_string()
    }
}

impl KeychainStore {
    /// This channel's item; `TEMPEST_KEYCHAIN_SERVICE` moves it, for tests
    /// and smoke runs.
    pub fn new(paths: &Paths, tracker: IssueTracker) -> Self {
        let (suffix, account, lock_name, rev_name) = match tracker {
            IssueTracker::Linear => {
                ("linear", "LINEAR_SIGN_IN", "linear-auth.lock", "linear-auth.rev")
            }
            IssueTracker::Ptrack => {
                ("ptrack", "PTRACK_SIGN_IN", "ptrack-auth.lock", "ptrack-auth.rev")
            }
        };
        let service = match tempest_core::secrets::keychain_service_override() {
            Some(service) => format!("{service}-{suffix}"),
            None => format!("{}-{suffix}", tempest_core::config::default_dir_name()),
        };
        let root_dir = paths.root().to_path_buf();
        Self {
            tracker,
            account,
            rev_name,
            keychain: MacKeychain::new(service),
            lock_file: root_dir.join(lock_name),
            rev_file: root_dir.join(rev_name),
            root_dir,
        }
    }

    fn bump_revision(&self) -> Result<()> {
        let token = random_revision_token();
        write_atomic_private_under(&self.root_dir, &[], self.rev_name, token.as_bytes())
            .map(|_| ())
            .map_err(|error| {
                self.error(format!("could not update {}: {error}", self.rev_file.display()))
            })
    }

    fn error(&self, text: impl ToString) -> Error {
        Error::Store(self.tracker, text.to_string())
    }
}

impl CredentialStore for KeychainStore {
    fn load(&self) -> Result<Option<Saved>> {
        match self.keychain.get(self.account) {
            Ok(Some(text)) => serde_json::from_str(&text)
                .map(Some)
                .map_err(|error| self.error(format!("the kept sign-in is unreadable: {error}"))),
            Ok(None) | Err(SecretError::Unsupported) => Ok(None),
            Err(error) => Err(self.error(error)),
        }
    }

    fn save(&self, saved: &Saved) -> Result<()> {
        let text = ascii_json(saved).map_err(|error| self.error(error))?;
        self.keychain.set(self.account, &text).map_err(|error| self.error(error))?;
        self.bump_revision()
    }

    fn clear(&self) -> Result<()> {
        self.keychain.delete(self.account).map_err(|error| self.error(error))?;
        self.bump_revision()
    }

    fn lock(&self) -> Result<Box<dyn Send>> {
        FileLock::acquire(&self.lock_file).map(|lock| Box::new(lock) as Box<dyn Send>).map_err(
            |error| self.error(format!("could not lock {}: {error}", self.lock_file.display())),
        )
    }

    fn revision(&self) -> Option<String> {
        match fs::read_to_string(&self.rev_file) {
            Ok(token) => Some(token),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Some(String::new()),
            Err(_) => None,
        }
    }
}

/// `saved` as JSON in ASCII only: anything else in a string (a name such as
/// "José") is written `\u00e9`. `security` hands back a password holding
/// other bytes in hexadecimal, which would make the item unreadable; the
/// escapes read back as the same text.
fn ascii_json(saved: &Saved) -> serde_json::Result<String> {
    let text = serde_json::to_string(saved)?;
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            // Outside ASCII, a character can only be inside a JSON string.
            let mut units = [0u16; 2];
            for unit in c.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    Ok(out)
}

/// An exclusive `flock` on a file, released when dropped.
struct FileLock {
    file: fs::File,
}

impl FileLock {
    fn acquire(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file =
            OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path)?;
        #[cfg(unix)]
        loop {
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
                break;
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
        Ok(Self { file })
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// A store in memory, for tests.
#[derive(Default)]
pub struct MemoryStore {
    saved: Mutex<Option<Saved>>,
    /// Whether the lock is held, and a wake-up for those waiting on it.
    held: Arc<(Mutex<bool>, Condvar)>,
    /// Bumped on every save/clear so multiple `Auth` handles sharing this
    /// store observe credential changes.
    revision: AtomicU64,
}

impl MemoryStore {
    pub fn with(saved: Saved) -> Self {
        Self { saved: Mutex::new(Some(saved)), held: Arc::default(), revision: AtomicU64::new(0) }
    }
}

/// Releases a [`MemoryStore`] lock when dropped.
struct MemoryLock(Arc<(Mutex<bool>, Condvar)>);

impl Drop for MemoryLock {
    fn drop(&mut self) {
        let (held, wake) = &*self.0;
        *held.lock().unwrap() = false;
        wake.notify_one();
    }
}

impl CredentialStore for MemoryStore {
    fn load(&self) -> Result<Option<Saved>> {
        Ok(self.saved.lock().unwrap().clone())
    }

    fn save(&self, saved: &Saved) -> Result<()> {
        *self.saved.lock().unwrap() = Some(saved.clone());
        self.revision.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    fn clear(&self) -> Result<()> {
        *self.saved.lock().unwrap() = None;
        self.revision.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    fn lock(&self) -> Result<Box<dyn Send>> {
        let (held, wake) = &*self.held;
        let mut is_held = held.lock().unwrap();
        while *is_held {
            is_held = wake.wait(is_held).unwrap();
        }
        *is_held = true;
        Ok(Box::new(MemoryLock(self.held.clone())))
    }

    fn revision(&self) -> Option<String> {
        Some(self.revision.load(Ordering::Acquire).to_string())
    }
}

/// Snapshot of the active Claude Linear connection used to scope cached
/// connector capability findings across reconnects and separate processes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeConnectionSnapshot {
    pub(crate) auth_generation: u64,
    pub(crate) store_revision: Option<String>,
    pub(crate) mcp_server: Option<String>,
    pub(crate) account: Option<Account>,
}

/// The sign-in in use: where it is kept, and Linear's addresses for
/// refreshing it (a ptrack sign-in has its server's in it).
#[derive(Clone)]
pub struct Auth {
    tracker: IssueTracker,
    store: Arc<dyn CredentialStore>,
    endpoints: Endpoints,
    client_id: String,
    /// Whether a key in the environment counts.
    use_environment: bool,
    /// Monotonic counter bumped whenever credentials are saved or disconnected,
    /// used by `LinearClient` to invalidate per-connection capability caches.
    generation: Arc<AtomicU64>,
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Auth")
            .field("tracker", &self.tracker)
            .field("endpoints", &self.endpoints)
            .finish_non_exhaustive()
    }
}

impl Auth {
    /// This channel's kept sign-in, against Linear itself.
    pub fn from_env() -> Self {
        Self::from_paths(&Paths::from_env())
    }

    /// This channel's kept sign-in using `paths` for the refresh lock file,
    /// against Linear itself.
    pub fn from_paths(paths: &Paths) -> Self {
        Self {
            use_environment: true,
            ..Self::new(
                Arc::new(KeychainStore::new(paths, IssueTracker::Linear)),
                Endpoints::default(),
            )
        }
    }

    /// This channel's kept ptrack sign-in.
    pub fn ptrack_from_paths(paths: &Paths) -> Self {
        Self {
            use_environment: true,
            ..Self::ptrack(Arc::new(KeychainStore::new(paths, IssueTracker::Ptrack)))
        }
    }

    /// A ptrack sign-in kept in `store`.
    pub fn ptrack(store: Arc<dyn CredentialStore>) -> Self {
        Self { tracker: IssueTracker::Ptrack, ..Self::new(store, Endpoints::default()) }
    }

    /// A sign-in kept in `store`, against `endpoints`. `LINEAR_API_KEY` in
    /// the environment is used only by [`Auth::from_env`].
    pub fn new(store: Arc<dyn CredentialStore>, endpoints: Endpoints) -> Self {
        Self {
            tracker: IssueTracker::Linear,
            store,
            endpoints,
            client_id: oauth::CLIENT_ID.to_owned(),
            use_environment: false,
            generation: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn tracker(&self) -> IssueTracker {
        self.tracker
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Returns `Ok(Some(snapshot))` when connected through Claude Code,
    /// `Ok(None)` when connected directly via OAuth/API key, or `Err` when
    /// not connected or stored settings are invalid.
    ///
    /// Reads in reverse order of `save`/`disconnect` (`generation` → `revision`
    /// → `load`) so a concurrent reconnect cannot pair an old call with the
    /// new connection's cache key.
    pub(crate) fn claude_connection_snapshot(&self) -> Result<Option<ClaudeConnectionSnapshot>> {
        let auth_generation = self.generation();
        let store_revision = self.store.revision();
        match self.store.load()? {
            Some(Saved { credentials: Credentials::Claude { mcp_server }, account }) => {
                let validated = crate::claude::validate_stored_mcp_server(mcp_server.as_deref())?;
                Ok(Some(ClaudeConnectionSnapshot {
                    auth_generation,
                    store_revision,
                    mcp_server: validated,
                    account,
                }))
            }
            Some(_) => Ok(None),
            None if self.environment()?.is_some() => Ok(None),
            None => Err(Error::NotConnected(self.tracker)),
        }
    }

    pub fn endpoints(&self) -> &Endpoints {
        &self.endpoints
    }

    /// What the environment says to connect with, when no sign-in is kept.
    fn environment(&self) -> Result<Option<Credentials>> {
        if !self.use_environment {
            return Ok(None);
        }
        let variable = |name: &str| {
            std::env::var(name)
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        };
        match self.tracker {
            IssueTracker::Linear => {
                Ok(variable(API_KEY_VAR).map(|key| Credentials::ApiKey { key }))
            }
            IssueTracker::Ptrack => {
                ptrack::from_variables(variable(ptrack::API_KEY_VAR), variable(ptrack::ADDRESS_VAR))
            }
        }
    }

    /// The sign-in kept (or else given by the environment), as it is: never
    /// refreshed, so nothing is asked of anyone. `None` if there is none or
    /// it cannot be read.
    pub(crate) fn kept(&self) -> Option<Credentials> {
        match self.store.load() {
            Ok(Some(saved)) => Some(saved.credentials),
            Ok(None) => self.environment().ok().flatten(),
            Err(_) => None,
        }
    }

    /// How Tempest is connected, without asking the tracker.
    pub fn connection(&self) -> Result<Connection> {
        Ok(match self.store.load()? {
            Some(Saved { credentials: Credentials::OAuth { .. }, account }) => {
                Connection::OAuth(account)
            }
            Some(Saved {
                credentials: Credentials::ApiKey { .. } | Credentials::Ptrack { .. },
                account,
            }) => Connection::ApiKey(account),
            Some(Saved { credentials: Credentials::Claude { .. }, account }) => {
                Connection::Claude(account)
            }
            None if self.environment()?.is_some() => Connection::Environment,
            None => Connection::NotConnected,
        })
    }

    /// The configured custom Claude MCP server name when connected via Claude,
    /// or `None` otherwise. Validates any stored value before returning it.
    pub fn claude_mcp_server(&self) -> Result<Option<String>> {
        match self.store.load()? {
            Some(Saved { credentials: Credentials::Claude { mcp_server }, .. }) => {
                crate::claude::validate_stored_mcp_server(mcp_server.as_deref())
            }
            _ => Ok(None),
        }
    }

    /// The ptrack server Tempest is connected to.
    pub fn server_address(&self) -> Result<Option<String>> {
        let credentials = match self.store.load()? {
            Some(saved) => Some(saved.credentials),
            None => self.environment()?,
        };
        Ok(credentials.and_then(|c| c.server_address().map(str::to_owned)))
    }

    /// The signed-in person cached alongside the stored credentials, if any.
    pub fn account(&self) -> Result<Option<Account>> {
        Ok(self.store.load()?.and_then(|saved| saved.account))
    }

    /// Whether the current connection can write (update issue statuses).
    /// Returns `false` when not connected or when connected with an older
    /// read-only OAuth sign-in.
    pub fn has_write_scope(&self) -> Result<bool> {
        Ok(match self.store.load()? {
            Some(saved) => saved.credentials.has_write_scope(),
            None => self.environment()?.is_some(),
        })
    }

    /// Credentials to send now, refreshed first if they are about to run out.
    pub fn current(&self) -> Result<Credentials> {
        match self.store.load()? {
            Some(saved) if saved.credentials.expires_within(now_secs(), REFRESH_MARGIN_SECS) => {
                self.refresh(&saved.credentials)
            }
            Some(saved) => Ok(saved.credentials),
            None => self.environment()?.ok_or(Error::NotConnected(self.tracker)),
        }
    }

    /// The tracker refused `used`: refresh if it was an OAuth token (it may have
    /// been revoked or run out early), or say the key is no good.
    pub fn after_refusal(&self, used: &Credentials, detail: &str) -> Result<Credentials> {
        match used {
            Credentials::OAuth { .. } => self.refresh(used),
            Credentials::ApiKey { .. } | Credentials::Ptrack { .. } => {
                Err(Error::SignInExpired(self.tracker, detail.to_owned()))
            }
            Credentials::Claude { .. } => Err(Error::Api(self.tracker, detail.to_owned())),
        }
    }

    /// Refresh `stale`, unless another process already has.
    fn refresh(&self, stale: &Credentials) -> Result<Credentials> {
        let _lock = self.store.lock()?;
        let Some(saved) = self.store.load()? else {
            return Err(Error::NotConnected(self.tracker));
        };
        if &saved.credentials != stale
            && !saved.credentials.expires_within(now_secs(), REFRESH_MARGIN_SECS)
        {
            return Ok(saved.credentials);
        }
        let Credentials::OAuth { refresh_token, .. } = &saved.credentials else {
            return Ok(saved.credentials);
        };
        let fresh = oauth::refresh(&self.endpoints, &self.client_id, refresh_token)?;
        self.store.save(&Saved { credentials: fresh.clone(), account: saved.account })?;
        Ok(fresh)
    }

    /// Keep a new sign-in, replacing any before it. A replaced OAuth
    /// sign-in is revoked at Linear first (as [`Auth::disconnect`] does). If
    /// Linear cannot be told, the current sign-in is kept and the error says
    /// so, rather than leaving it active at Linear with nothing in Tempest
    /// that could revoke it later; new OAuth tokens that were not kept are
    /// revoked in turn, if Linear can be told.
    pub fn save(&self, credentials: Credentials, account: Option<Account>) -> Result<()> {
        let credentials = match credentials {
            Credentials::Claude { mcp_server } => Credentials::Claude {
                mcp_server: crate::claude::validate_stored_mcp_server(mcp_server.as_deref())?,
            },
            other => other,
        };
        let _lock = self.store.lock()?;
        if let Some(Saved { credentials: old @ Credentials::OAuth { .. }, .. }) =
            self.store.load()?
            && old != credentials
            && let Credentials::OAuth { refresh_token, .. } = &old
            && let Err(error) = oauth::revoke(&self.endpoints, refresh_token, "refresh_token")
        {
            if let Credentials::OAuth { refresh_token: new, .. } = &credentials {
                let _ = oauth::revoke(&self.endpoints, new, "refresh_token");
            }
            return Err(Error::NotReplaced(error.to_string()));
        }
        self.store.save(&Saved { credentials, account })?;
        self.generation.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    /// Revoke an OAuth sign-in at Linear, then forget it. If Linear cannot
    /// be told, the sign-in is kept and the error says so: forgetting it
    /// would leave Tempest authorized at Linear with nothing here to revoke
    /// it with. An API key is only forgotten (it is revoked in the tracker's
    /// own settings).
    pub fn disconnect(&self) -> Result<()> {
        let _lock = self.store.lock()?;
        if let Some(Saved { credentials: Credentials::OAuth { refresh_token, .. }, .. }) =
            self.store.load()?
        {
            oauth::revoke(&self.endpoints, &refresh_token, "refresh_token")
                .map_err(|error| Error::NotRevoked(error.to_string()))?;
        }
        self.store.clear()?;
        self.generation.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_round_trip_and_hide_secrets() {
        let saved = Saved {
            credentials: Credentials::OAuth {
                access_token: "AT".into(),
                refresh_token: "RT".into(),
                expires_at: 100,
                scope: "read".into(),
            },
            account: Some(Account {
                name: "Matt".into(),
                email: "m@example.com".into(),
                organization: "Acme".into(),
                url_key: "acme".into(),
            }),
        };
        let text = serde_json::to_string(&saved).unwrap();
        assert!(text.contains(r#""kind":"oauth""#), "{text}");
        assert!(!text.contains('\n'));
        assert_eq!(serde_json::from_str::<Saved>(&text).unwrap(), saved);
        // Kept in ASCII, so the Keychain hands it back as it was.
        let named = Saved {
            account: Some(Account { name: "José 😀".into(), ..saved.account.clone().unwrap() }),
            ..saved.clone()
        };
        let kept = ascii_json(&named).unwrap();
        assert!(kept.is_ascii(), "{kept}");
        assert!(kept.contains(r"Jos\u00e9 \ud83d\ude00"), "{kept}");
        assert_eq!(serde_json::from_str::<Saved>(&kept).unwrap(), named);

        let shown = format!("{saved:?}");
        assert!(!shown.contains("AT") && !shown.contains("RT"), "{shown}");

        assert_eq!(saved.credentials.authorization(), "Bearer AT");
        assert_eq!(Credentials::ApiKey { key: "lin_api_x".into() }.authorization(), "lin_api_x");
        assert!(saved.credentials.expires_within(50, 60));
        assert!(!saved.credentials.expires_within(10, 60));
    }

    #[test]
    fn not_connected_without_a_sign_in() {
        let auth = Auth::new(Arc::new(MemoryStore::default()), Endpoints::at("http://127.0.0.1:1"));
        assert_eq!(auth.connection().unwrap(), Connection::NotConnected);
        assert_eq!(auth.current().unwrap_err(), Error::NotConnected(IssueTracker::Linear));
    }

    #[test]
    fn keychain_store_revision_reports_unreadable_path_and_errors_on_write_failure() {
        let unique = format!(
            "tempest-linear-rev-test-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        fs::create_dir_all(&dir).unwrap();
        let store = KeychainStore::new(&Paths::new(dir.clone()), IssueTracker::Linear);

        // Missing file before first save is a known empty revision.
        assert_eq!(store.revision().as_deref(), Some(""));

        // Bumping writes a non-empty token that changes on every bump.
        store.bump_revision().unwrap();
        let first = store.revision().expect("readable revision after bump");
        assert!(!first.is_empty());
        store.bump_revision().unwrap();
        let second = store.revision().expect("readable revision after second bump");
        assert_ne!(first, second);

        // If `linear-auth.rev` is a directory, reading returns None (disabling caching)
        // and bumping returns an error instead of silently succeeding.
        fs::remove_file(&store.rev_file).unwrap();
        fs::create_dir(&store.rev_file).unwrap();
        assert_eq!(store.revision(), None);
        assert!(store.bump_revision().is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
