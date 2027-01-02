//! Terminals hosted by herdr-core, so they outlive the app.
//!
//! The core keeps each terminal's screen and history. The app therefore
//! holds a [`Terminal`] (an emulator) only for terminals on screen:
//! [`SessionHost::open`] attaches and the core repaints; dropping the
//! `Terminal` detaches and the program runs on.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use futures::channel::mpsc::UnboundedReceiver;
use parking_lot::Mutex;
use serde_json::Value;
use tempest_hc::{AttachSink, Attachment, HcClient, HcError, HcTerminal, RunParams};

use crate::{Backend, Feeder, TermSize, Terminal, TerminalEvent};

pub use tempest_hc::labels::{
    INSTANCE as LABEL_INSTANCE, KIND as LABEL_KIND, OWNER as LABEL_OWNER,
    TERMINAL as LABEL_TERMINAL, WORKTREE as LABEL_WORKTREE,
};

fn new_instance_nonce() -> String {
    let mut bytes = [0u8; 16];
    let filled = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes))
        .is_ok();
    if !filled {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = u64::from(std::process::id());
        bytes[..8].copy_from_slice(&(now ^ (pid << 32)).to_le_bytes());
        bytes[8..].copy_from_slice(&seq.to_le_bytes());
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Lines of history the core replays above the screen on attach.
const ATTACH_HISTORY: u32 = 5_000;

/// Optional pre-launch lock hook invoked immediately before `SessionHost` calls
/// `client.run` to start a new hosted terminal. The returned guard is held
/// until `client.run` finishes registering the terminal in herdr-core; returning
/// `Err(message)` refuses the launch without starting a process.
#[derive(Clone)]
pub struct PreLaunchLock(
    pub Arc<dyn Fn() -> Result<Box<dyn std::any::Any + Send>, String> + Send + Sync>,
);

impl std::fmt::Debug for PreLaunchLock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PreLaunchLock(..)")
    }
}

/// What a tab wants running.
#[derive(Clone, Debug, Default)]
pub struct OpenSpec {
    pub terminal_id: String,
    /// Program and arguments, used only if the terminal is not already running.
    pub command: Vec<String>,
    pub cwd: Option<String>,
    pub env: BTreeMap<String, String>,
    pub worktree: String,
    /// The tab kind: shell, claude, and so on.
    pub kind: String,
    /// Anything else to record on the terminal when it is started.
    pub labels: BTreeMap<String, String>,
    /// The machine to run it on, when not this one; `cwd` and `env` are
    /// then that machine's.
    pub machine: Option<String>,
    /// What an earlier terminal of this tab last showed (as
    /// [`Terminal::serialize`] gives it), to put above a program that is
    /// started anew. Not used when the program is found still running:
    /// the core has its history.
    pub restored: Option<String>,
    /// When true, only attach to an already-existing terminal and never start
    /// a new process (preventing an empty `command` from spawning a shell
    /// labeled as an agent if the terminal vanished before attach).
    pub attach_only: bool,
    /// When set on a remote launch (`machine: Some(_)`), `connect_terminal`
    /// requires the connected machine's `id` to still equal this exact
    /// registration ID right before calling `client.run`, aborting if the
    /// alias was removed and re-added with the same target.
    pub expected_machine_id: Option<String>,
    /// When set on a remote launch (`machine: Some(_)`), `connect_terminal`
    /// requires the connected machine's `target` to still equal this exact
    /// string right before calling `client.run`, aborting if the SSH alias was
    /// reassigned while waiting or reconnecting.
    pub expected_machine_target: Option<String>,
    /// Optional `(generation_counter, expected_generation)` checked both while
    /// waiting for a machine and right before calling `client.run`, so revoking
    /// Keychain consent or changing host state after `open` aborts a
    /// credential-bearing launch before it can dispatch.
    pub launch_guard: Option<(Arc<std::sync::atomic::AtomicU64>, u64)>,
    /// Optional lock acquired right before `client.run` creates a new hosted
    /// terminal and held through registration (used to serialize local
    /// terminal/agent creation against worktree deletion).
    pub pre_launch_lock: Option<PreLaunchLock>,
}

enum ConnectOutcome {
    Created,
    Reattached,
    Cancelled,
}

enum ConnectError {
    /// Failed before or during `client.run` (no process was created).
    Launch(HcError),
    /// Failed while attaching to an already-created or existing hosted terminal.
    Attach(HcError),
}

/// Cap on keystrokes buffered while an initial hosted attachment is still opening.
const MAX_QUEUED_INPUT: usize = 64 * 1024;

/// Environment variable carrying the comma-separated names of Keychain
/// variables forwarded into a hosted agent launch (matches
/// `tempest_core::agents::GIVEN_ENV_NAMES`).
const AGENT_ENV_NAMES: &str = "TEMPEST_AGENT_ENV_NAMES";

fn env_secret_values(env: &BTreeMap<String, String>) -> Vec<String> {
    let Some(names) = env.get(AGENT_ENV_NAMES) else {
        return Vec::new();
    };
    let mut values = Vec::new();
    for name in names.split(',').map(str::trim).filter(|name| !name.is_empty()) {
        if let Some(value) = env.get(name)
            && !value.is_empty()
            && !values.iter().any(|existing| existing == value)
        {
            values.push(value.clone());
        }
    }
    values
}

fn sanitize_hosted_error(error: &HcError, known_secrets: &[String]) -> String {
    tempest_core::redact::without_secrets_in_plain_output_with_known(
        &error.to_string(),
        known_secrets,
    )
}

fn apply_connect_result(
    result: Result<ConnectOutcome, ConnectError>,
    backend: &HcBackend,
    feeder: &Feeder,
) {
    apply_connect_result_with_secrets(result, &[], backend, feeder);
}

fn apply_connect_result_with_secrets(
    result: Result<ConnectOutcome, ConnectError>,
    known_secrets: &[String],
    backend: &HcBackend,
    feeder: &Feeder,
) {
    match result {
        Ok(ConnectOutcome::Created | ConnectOutcome::Reattached | ConnectOutcome::Cancelled) => {}
        Err(ConnectError::Launch(error)) => {
            let mut link = backend.0.lock();
            link.queued.clear();
            drop(link);
            let message = sanitize_hosted_error(&error, known_secrets);
            let rendered = message.replace('\n', "\r\n");
            feeder.feed(format!("\x1b[31m{rendered}\x1b[0m\r\n").as_bytes());
            feeder.spawn_failed(message);
            feeder.exited(None);
        }
        Err(ConnectError::Attach(error)) => {
            // The hosted process already exists (was just created or is still
            // running on the host); mark attachment failed, drop queued input
            // so keystrokes cannot accumulate unboundedly, and offer Enter to
            // reconnect without emitting `SpawnFailed` or a fake `Exit`.
            {
                let mut link = backend.0.lock();
                link.attach_failed = true;
                link.queued.clear();
            }
            let message = sanitize_hosted_error(&error, known_secrets);
            let rendered = message.replace('\n', "\r\n");
            feeder.feed(
                format!(
                    "\x1b[31m{rendered}\x1b[0m\r\n\x1b[90mPress Enter to reconnect.\x1b[0m\r\n"
                )
                .as_bytes(),
            );
        }
    }
}

#[derive(Clone)]
struct ReconnectInfo {
    host: SessionHost,
    feeder: Feeder,
    terminal_id: String,
    worktree: String,
    kind: String,
    machine: Option<String>,
    /// Exact SSH target bound to this hosted terminal when opened or observed,
    /// so attach retries fail closed if the SSH alias is rebound to another host.
    expected_machine_target: Option<String>,
    /// Permanent remote herdr-core id (`Machine.id`) observed when opened.
    expected_machine_id: Option<String>,
    /// Per-terminal random instance nonce (`tempest.instance`) observed on the
    /// original terminal.
    expected_instance: Option<String>,
    /// Original terminal creation timestamp (`HcTerminal.created_ms`).
    expected_created_ms: Option<u64>,
    launch_guard: Option<(Arc<std::sync::atomic::AtomicU64>, u64)>,
    #[cfg(test)]
    before_attach_hook: Option<Arc<dyn Fn() + Send + Sync>>,
}

#[derive(Default)]
struct Link {
    attachment: Option<Attachment>,
    /// Typed before the stream was open (bounded atomically to [`MAX_QUEUED_INPUT`]).
    queued: Vec<u8>,
    /// True once a buffer-full notice has been shown for the current connect attempt.
    overflow_notified: bool,
    size: Option<TermSize>,
    released: bool,
    /// True after attaching to an existing/created hosted terminal failed;
    /// ordinary input is rejected and Enter retries attachment to `attached_address`.
    attach_failed: bool,
    /// Authoritative host terminal address (`t7` or `machine/t7`) retained once
    /// creation or lookup succeeds, so attach retries never re-run the command.
    attached_address: Option<String>,
    /// Feeder handle for notifying the terminal on pre-attach input overflow;
    /// cleared on [`Backend::release`].
    feeder: Option<Feeder>,
    /// Reconnection context cleared on [`Backend::release`].
    reconnect: Option<ReconnectInfo>,
}

fn spawn_connect_worker(
    host: SessionHost,
    spec: OpenSpec,
    size: TermSize,
    backend: HcBackend,
    feeder: Feeder,
) {
    let spawned = std::thread::Builder::new().name("hc-open".into()).spawn({
        let feeder = feeder.clone();
        let backend = backend.clone();
        move || {
            let known_secrets = env_secret_values(&spec.env);
            let result = host.connect_terminal(&spec, size, &backend, &feeder);
            apply_connect_result_with_secrets(result, &known_secrets, &backend, &feeder);
        }
    });
    if spawned.is_err() {
        let mut link = backend.0.lock();
        link.attach_failed = true;
        link.queued.clear();
        drop(link);
        feeder.feed(b"\x1b[31mCould not start a thread for this terminal.\x1b[0m\r\n");
    }
}

fn spawn_reattach_worker(info: ReconnectInfo, address: String, size: TermSize, backend: HcBackend) {
    let fallback_feeder = info.feeder.clone();
    let spawned = std::thread::Builder::new().name("hc-reattach".into()).spawn({
        let backend = backend.clone();
        let feeder = info.feeder.clone();
        move || {
            let result =
                info.host.reattach_existing_address(&info, &address, size, &backend, &feeder);
            apply_connect_result(result, &backend, &feeder);
        }
    });
    if spawned.is_err() {
        let mut link = backend.0.lock();
        link.attach_failed = true;
        link.queued.clear();
        drop(link);
        fallback_feeder.feed(b"\x1b[31mCould not start a thread for this terminal.\x1b[0m\r\n");
    }
}

/// A terminal's connection to the core. Input typed before the attach
/// completes is held (atomically bounded) and sent once it does.
#[derive(Clone, Default)]
struct HcBackend(Arc<Mutex<Link>>);

impl Backend for HcBackend {
    fn write(&self, bytes: &[u8]) {
        enum Action {
            None,
            Reconnect { info: Box<ReconnectInfo>, address: String, size: TermSize },
            NotifyOverflow(Feeder),
        }
        let action = {
            let mut link = self.0.lock();
            if let Some(attachment) = &link.attachment {
                attachment.write(bytes);
                return;
            }
            if link.attach_failed {
                if !link.released && bytes.iter().any(|&b| b == b'\r' || b == b'\n') {
                    if let (Some(info), Some(address)) =
                        (link.reconnect.clone(), link.attached_address.clone())
                    {
                        link.attach_failed = false;
                        link.overflow_notified = false;
                        let size = link.size.unwrap_or_else(|| TermSize::new(80, 24));
                        Action::Reconnect { info: Box::new(info), address, size }
                    } else {
                        Action::None
                    }
                } else {
                    Action::None
                }
            } else if link.queued.len().saturating_add(bytes.len()) <= MAX_QUEUED_INPUT {
                link.queued.extend_from_slice(bytes);
                Action::None
            } else if !link.overflow_notified {
                link.overflow_notified = true;
                link.feeder
                    .clone()
                    .or_else(|| link.reconnect.as_ref().map(|info| info.feeder.clone()))
                    .map_or(Action::None, Action::NotifyOverflow)
            } else {
                Action::None
            }
        };
        match action {
            Action::None => {}
            Action::Reconnect { info, address, size } => {
                info.feeder.feed(b"\x1b[90mReconnecting...\x1b[0m\r\n");
                spawn_reattach_worker(*info, address, size, self.clone());
            }
            Action::NotifyOverflow(feeder) => {
                feeder.feed(
                    b"\r\n\x1b[33m[Input buffer full while connecting; input dropped.]\x1b[0m\r\n",
                );
            }
        }
    }

    fn resize(&self, size: TermSize) {
        let mut link = self.0.lock();
        link.size = Some(size);
        if let Some(attachment) = &link.attachment {
            attachment.resize(size.cols, size.rows);
        }
    }

    fn release(&self) {
        let mut link = self.0.lock();
        link.released = true;
        // Dropping the attachment detaches; the program runs on.
        link.attachment = None;
        link.queued.clear();
        link.attached_address = None;
        link.feeder = None;
        link.reconnect = None;
    }
}

struct Sink(Feeder);

impl Sink {
    fn deliver_closed(feeder: &Feeder, reason: Value) {
        match reason.get("reason").and_then(Value::as_str) {
            Some(_) => {
                let code = reason.get("exit_code").and_then(Value::as_u64).map(|code| code as u32);
                feeder.exited(code);
            }
            // The connection dropped; the program may well still be running.
            None => feeder.feed(b"\r\n\x1b[33m[Lost the connection to herdr-core.]\x1b[0m\r\n"),
        }
    }
}

impl AttachSink for Sink {
    fn data(&mut self, bytes: &[u8]) {
        self.0.feed(bytes);
    }

    fn closed(&mut self, reason: Value) {
        Self::deliver_closed(&self.0, reason);
    }
}

enum GatedSinkState {
    Pending { buffered: Vec<Vec<u8>>, closed: Option<Value> },
    Approved,
    Rejected,
}

/// Buffers all incoming stream bytes from `terminal.attach` until the caller
/// verifies the atomically returned `AttachResult.terminal` and approves the
/// channel; on mismatch, `reject()` drops all buffered bytes so nothing from a
/// wrong host ever paints into the terminal view.
struct GatedSink {
    feeder: Feeder,
    state: Arc<Mutex<GatedSinkState>>,
}

struct GatedSinkHandle {
    feeder: Feeder,
    state: Arc<Mutex<GatedSinkState>>,
}

impl GatedSink {
    fn new(feeder: Feeder) -> (Self, GatedSinkHandle) {
        let state =
            Arc::new(Mutex::new(GatedSinkState::Pending { buffered: Vec::new(), closed: None }));
        (
            Self { feeder: feeder.clone(), state: Arc::clone(&state) },
            GatedSinkHandle { feeder, state },
        )
    }
}

impl GatedSinkHandle {
    fn approve(&self) {
        let mut state = self.state.lock();
        if let GatedSinkState::Pending { buffered, closed } =
            std::mem::replace(&mut *state, GatedSinkState::Approved)
        {
            for chunk in buffered {
                self.feeder.feed(&chunk);
            }
            if let Some(reason) = closed {
                Sink::deliver_closed(&self.feeder, reason);
            }
        }
    }

    fn finish_exited(&self, bound_code: Option<u32>) {
        let prev = {
            let mut state = self.state.lock();
            std::mem::replace(&mut *state, GatedSinkState::Rejected)
        };
        if let GatedSinkState::Pending { buffered, closed } = prev {
            for chunk in buffered {
                self.feeder.feed(&chunk);
            }
            let stream_code = closed
                .as_ref()
                .filter(|reason| reason.get("reason").and_then(Value::as_str).is_some())
                .and_then(|reason| reason.get("exit_code").and_then(Value::as_u64))
                .map(|code| code as u32);
            self.feeder.exited(bound_code.or(stream_code));
        }
    }

    fn reject(&self) {
        *self.state.lock() = GatedSinkState::Rejected;
    }
}

impl AttachSink for GatedSink {
    fn data(&mut self, bytes: &[u8]) {
        let mut state = self.state.lock();
        match &mut *state {
            GatedSinkState::Pending { buffered, .. } => buffered.push(bytes.to_vec()),
            GatedSinkState::Approved => self.feeder.feed(bytes),
            GatedSinkState::Rejected => {}
        }
    }

    fn closed(&mut self, reason: Value) {
        let mut state = self.state.lock();
        match &mut *state {
            GatedSinkState::Pending { closed, .. } => *closed = Some(reason),
            GatedSinkState::Approved => Sink::deliver_closed(&self.feeder, reason),
            GatedSinkState::Rejected => {}
        }
    }
}

/// The `kind` of a terminal that runs a script of the Run pane. Its output
/// is the point of it, so a short script that has ended on another machine
/// by the time it is attached still shows what it printed (read with its
/// identity checked before and after).
pub const RUN_KIND: &str = "run";

/// Whether a terminal's address (`machine/t7`) is on another machine.
pub fn is_remote(address: &str) -> bool {
    address.contains('/')
}

/// What a terminal says while the machine it belongs to is out of reach.
pub fn waiting_line(machine: &tempest_hc::Machine) -> String {
    match (machine.state.as_str(), machine.why.as_deref()) {
        ("needs_login", _) => {
            format!("{} needs a password or a code. Log in from Settings, SSH Hosts.", machine.name)
        }
        ("connecting", _) => format!("Connecting to {}…", machine.name),
        (_, Some(why)) => format!("Waiting for {}: {why}", machine.name),
        _ => format!("Waiting for {}…", machine.name),
    }
}

/// A lock for starting the terminal with this id. Two views of one tab
/// opened at once each look for its terminal before either has started
/// it: one at a time, the second finds the one the first started.
fn start_lock(terminal_id: &str) -> Arc<Mutex<()>> {
    static STARTING: std::sync::OnceLock<Mutex<BTreeMap<String, std::sync::Weak<Mutex<()>>>>> =
        std::sync::OnceLock::new();
    let mut starting = STARTING.get_or_init(Default::default).lock();
    if let Some(lock) = starting.get(terminal_id).and_then(std::sync::Weak::upgrade) {
        return lock;
    }
    // Locks no start holds any longer are let go of here.
    starting.retain(|_, lock| lock.strong_count() > 0);
    let lock = Arc::new(Mutex::new(()));
    starting.insert(terminal_id.to_owned(), Arc::downgrade(&lock));
    lock
}

/// The app's handle on the core that hosts its terminals.
#[derive(Clone)]
pub struct SessionHost {
    client: HcClient,
}

impl SessionHost {
    /// Connect to the core for `session`, starting it if needed.
    pub fn connect(session: &str, hc_path: &Path) -> Result<SessionHost, HcError> {
        Ok(SessionHost { client: HcClient::connect(session, hc_path)? })
    }

    pub fn from_client(client: HcClient) -> SessionHost {
        SessionHost { client }
    }

    pub fn client(&self) -> &HcClient {
        &self.client
    }

    fn ours() -> BTreeMap<String, String> {
        BTreeMap::from([(LABEL_OWNER.to_owned(), "1".to_owned())])
    }

    /// Hear about every change to Tempest's terminals, and when the
    /// connection is lost. See [`HcClient::subscribe`].
    pub fn subscribe(
        &self,
        handler: impl FnMut(tempest_hc::HcNotice) + Send + 'static,
    ) -> Result<Vec<HcTerminal>, HcError> {
        self.client.subscribe(&Self::ours(), handler)
    }

    pub fn is_connected(&self) -> bool {
        self.client.is_connected()
    }

    /// Whether a remote terminal's `worktree` label belongs to the exact SSH
    /// machine named in its core address (rejecting spoofed remote labels
    /// claiming a local path or another host).
    pub fn valid_remote_ownership(terminal: &HcTerminal) -> bool {
        if !is_remote(&terminal.address) {
            return true;
        }
        let Some((addr_machine, _)) = terminal.address.split_once('/') else {
            return false;
        };
        let Some(worktree) = terminal.labels.get(LABEL_WORKTREE) else {
            return false;
        };
        let Some(rest) = worktree.strip_prefix("ssh://") else {
            return false;
        };
        let Some((wt_machine, _)) = rest.split_once('/') else {
            return false;
        };
        wt_machine == addr_machine
    }

    /// Tempest's live terminals, by the terminal id their tab uses.
    /// Remote terminals whose `worktree` label does not match their own SSH
    /// machine are excluded, and local terminals always take precedence over
    /// remote duplicates on an id collision.
    ///
    /// For those of one machine ask [`Self::hosted_on`], which leaves none out.
    pub fn hosted(&self) -> Result<BTreeMap<String, HcTerminal>, HcError> {
        let mut map: BTreeMap<String, HcTerminal> = BTreeMap::new();
        for terminal in self.client.list(&Self::ours())? {
            if !Self::valid_remote_ownership(&terminal) {
                continue;
            }
            let Some(id) = terminal.labels.get(LABEL_TERMINAL).cloned() else {
                continue;
            };
            let incoming_remote = is_remote(&terminal.address);
            if let Some(existing) = map.get(&id)
                && !is_remote(&existing.address)
                && incoming_remote
            {
                continue;
            }
            map.insert(id, terminal);
        }
        Ok(map)
    }

    /// Tempest's live terminals on one machine (this one when `None`), by terminal id,
    /// also those with the id of another.
    pub fn hosted_on(&self, machine: Option<&str>) -> Result<Vec<HcTerminal>, HcError> {
        let terminals = self.client.list(&Self::ours())?.into_iter().filter(|terminal| {
            terminal.labels.contains_key(LABEL_TERMINAL)
                && Self::valid_remote_ownership(terminal)
                && Self::matches_target(terminal, machine, None, None)
        });
        let mut terminals: Vec<HcTerminal> = terminals.collect();
        terminals.sort_by_cached_key(|terminal| {
            (terminal.labels.get(LABEL_TERMINAL).cloned(), terminal.address.clone())
        });
        Ok(terminals)
    }

    /// Whether `terminal` belongs to the requested machine (local when `None`,
    /// or `Some(machine)` on a remote host), and optionally matches the
    /// expected worktree and agent/tab kind. A `"shell"` tab may also adopt a
    /// stray `"editor"` terminal (since orphaned terminal editors are presented
    /// as shell tabs on adoption).
    fn matches_target(
        terminal: &HcTerminal,
        machine: Option<&str>,
        worktree: Option<&str>,
        kind: Option<&str>,
    ) -> bool {
        let on_expected_machine = match machine {
            None => !is_remote(&terminal.address),
            Some(name) => terminal.address.split_once('/').is_some_and(|(m, _)| m == name),
        };
        if !on_expected_machine {
            return false;
        }
        if let Some(expected_wt) = worktree.filter(|w| !w.is_empty())
            && terminal.labels.get(LABEL_WORKTREE).map(String::as_str) != Some(expected_wt)
        {
            return false;
        }
        if let Some(expected_kind) = kind.filter(|k| !k.is_empty()) {
            let actual = terminal.labels.get(LABEL_KIND).map(String::as_str);
            let kind_ok = actual == Some(expected_kind)
                || (expected_kind == "shell" && actual == Some("editor"));
            if !kind_ok {
                return false;
            }
        }
        true
    }

    fn find(
        &self,
        terminal_id: &str,
        machine: Option<&str>,
        worktree: Option<&str>,
        kind: Option<&str>,
    ) -> Result<Option<HcTerminal>, HcError> {
        let labels = BTreeMap::from([(LABEL_TERMINAL.to_owned(), terminal_id.to_owned())]);
        let mut found: Vec<HcTerminal> = self
            .client
            .list_all(&labels)?
            .into_iter()
            .filter(|terminal| Self::matches_target(terminal, machine, worktree, kind))
            .collect();
        // Should an id ever have a finished terminal and a live one, the live one is it.
        found.sort_by_key(|terminal| !terminal.is_live());
        Ok(found.into_iter().next())
    }

    /// A terminal for a tab: the running one if the core has it, otherwise
    /// a new one. Returns at once; starting and attaching happen on another
    /// thread, and the terminal shows the result when they finish.
    pub fn open(
        &self,
        spec: OpenSpec,
        size: TermSize,
    ) -> (Terminal, UnboundedReceiver<TerminalEvent>) {
        let backend = HcBackend::default();
        backend.0.lock().size = Some(size);
        let (terminal, feeder, events) = Terminal::with_backend(size, 0, Box::new(backend.clone()));
        {
            let mut link = backend.0.lock();
            link.feeder = Some(feeder.clone());
            link.reconnect = Some(ReconnectInfo {
                host: self.clone(),
                feeder: feeder.clone(),
                terminal_id: spec.terminal_id.clone(),
                worktree: spec.worktree.clone(),
                kind: spec.kind.clone(),
                machine: spec.machine.clone(),
                expected_machine_target: spec.expected_machine_target.clone(),
                expected_machine_id: spec.expected_machine_id.clone(),
                expected_instance: None,
                expected_created_ms: None,
                launch_guard: spec.launch_guard.clone(),
                #[cfg(test)]
                before_attach_hook: None,
            });
        }
        spawn_connect_worker(self.clone(), spec, size, backend, feeder);
        (terminal, events)
    }

    fn connect_terminal(
        &self,
        spec: &OpenSpec,
        size: TermSize,
        backend: &HcBackend,
        feeder: &Feeder,
    ) -> Result<ConnectOutcome, ConnectError> {
        // Held from the look for the terminal until it has been started,
        // and not while waiting for a machine: a view waiting behind
        // another waits only for one look and one start.
        let lock = start_lock(&spec.terminal_id);
        let (existing, starting, observed_machine_target, observed_machine_id) = match &spec.machine
        {
            None => {
                let starting = lock.lock();
                (
                    self.find(&spec.terminal_id, None, Some(&spec.worktree), Some(&spec.kind))
                        .map_err(ConnectError::Launch)?,
                    starting,
                    None,
                    None,
                )
            }
            Some(machine) => loop {
                // Until the machine answers, nothing is known about what
                // runs there: starting the program now could start it twice.
                if !self
                    .await_machine(
                        machine,
                        spec.expected_machine_target.as_deref(),
                        spec.launch_guard.as_ref(),
                        backend,
                        feeder,
                    )
                    .map_err(ConnectError::Launch)?
                {
                    return Ok(ConnectOutcome::Cancelled);
                }
                let starting = lock.lock();
                // And the answer that says the terminal is not there must
                // itself show the machine connected: one that dropped, or
                // was slow, between the two questions is left out of it.
                let labels =
                    BTreeMap::from([(LABEL_TERMINAL.to_owned(), spec.terminal_id.clone())]);
                let (mut found, machines) =
                    self.client.list_with_machines(&labels).map_err(ConnectError::Launch)?;
                if let Some(known) =
                    machines.iter().find(|known| known.name == *machine && known.is_connected())
                {
                    if let Some(want_id) = spec.expected_machine_id.as_deref()
                        && known.id != want_id
                    {
                        return Err(ConnectError::Launch(HcError::Refused {
                            kind: "registration_changed".to_owned(),
                            message: format!(
                                "SSH host registration for {machine} changed before launch; aborted."
                            ),
                        }));
                    }
                    if let Some(want_target) = spec.expected_machine_target.as_deref()
                        && known.target != want_target
                    {
                        return Err(ConnectError::Launch(HcError::Refused {
                            kind: "target_changed".to_owned(),
                            message: format!(
                                "SSH target for {machine} changed before launch; aborted."
                            ),
                        }));
                    }
                    found.retain(|terminal| {
                        Self::matches_target(
                            terminal,
                            Some(machine.as_str()),
                            Some(&spec.worktree),
                            Some(&spec.kind),
                        )
                    });
                    found.sort_by_key(|terminal| !terminal.is_live());
                    let machine_id = (!known.id.is_empty()).then(|| known.id.clone());
                    break (
                        found.into_iter().next(),
                        starting,
                        Some(known.target.clone()),
                        machine_id,
                    );
                }
                drop(starting);
            },
        };
        let (terminal, created) = match existing {
            Some(terminal) => (terminal, false),
            None => {
                if spec.attach_only {
                    return Err(ConnectError::Launch(HcError::Refused {
                        kind: "not_found".to_owned(),
                        message: "terminal ended before it could be attached".to_owned(),
                    }));
                }
                if let Some((counter, expected)) = &spec.launch_guard
                    && counter.load(std::sync::atomic::Ordering::SeqCst) != *expected
                {
                    return Err(ConnectError::Launch(HcError::Refused {
                        kind: "launch_invalidated".to_owned(),
                        message: "launch cancelled because host settings or credentials changed"
                            .to_owned(),
                    }));
                }
                // The tab was hidden or closed while this was under way:
                // nothing is started for a view that is gone.
                if backend.0.lock().released {
                    return Ok(ConnectOutcome::Cancelled);
                }
                if let Some(saved) = spec.restored.as_deref().filter(|saved| !saved.is_empty()) {
                    // Above the new program's screen, and scrolled off it:
                    // the core paints the screen when the view attaches.
                    feeder.feed(saved.as_bytes());
                    feeder.feed(b"\r\n\x1b[90m--- previous session restored ---\x1b[0m");
                    feeder.feed("\r\n".repeat(usize::from(size.rows)).as_bytes());
                }
                let mut labels = spec.labels.clone();
                labels.extend(Self::ours());
                labels.insert(LABEL_TERMINAL.to_owned(), spec.terminal_id.clone());
                labels.insert(LABEL_WORKTREE.to_owned(), spec.worktree.clone());
                labels.insert(LABEL_KIND.to_owned(), spec.kind.clone());
                labels.entry(LABEL_INSTANCE.to_owned()).or_insert_with(new_instance_nonce);
                // Acquire any caller-supplied launch lock (e.g. shared
                // per-worktree archive lock), validate that the local worktree
                // directory still exists under the lock, and hold the guard
                // until `client.run` finishes registering the terminal in core.
                let _pre_launch_guard = if let Some(lock) = &spec.pre_launch_lock {
                    Some((lock.0)().map_err(|message| {
                        ConnectError::Launch(HcError::Refused {
                            kind: "worktree_archiving".to_owned(),
                            message,
                        })
                    })?)
                } else {
                    None
                };
                if spec.machine.is_none() && spec.pre_launch_lock.is_some() {
                    if !spec.worktree.is_empty() && !std::path::Path::new(&spec.worktree).is_dir() {
                        return Err(ConnectError::Launch(HcError::Refused {
                            kind: "worktree_not_found".to_owned(),
                            message: format!(
                                "Worktree directory no longer exists: {}",
                                spec.worktree
                            ),
                        }));
                    }
                    if let Some(cwd) = spec.cwd.as_deref()
                        && !std::path::Path::new(cwd).is_dir()
                    {
                        return Err(ConnectError::Launch(HcError::Refused {
                            kind: "worktree_not_found".to_owned(),
                            message: format!("Worktree directory no longer exists: {cwd}"),
                        }));
                    }
                }
                let term = self
                    .client
                    .run(RunParams {
                        argv: spec.command.clone(),
                        cwd: spec.cwd.clone(),
                        env: spec.env.clone(),
                        labels,
                        cols: size.cols,
                        rows: size.rows,
                        on: spec.machine.clone(),
                    })
                    .map_err(ConnectError::Launch)?;
                drop(_pre_launch_guard);
                // Notify the view right after creation succeeds (before attach)
                // so a subsequent attach failure cannot falsely roll back a
                // created process.
                feeder.started();
                (term, true)
            }
        };
        drop(starting);
        let attach_info = {
            let mut link = backend.0.lock();
            link.attached_address = Some(terminal.address.clone());
            if let Some(reconnect) = link.reconnect.as_mut() {
                if let Some(target) = observed_machine_target
                    && reconnect.expected_machine_target.is_none()
                {
                    reconnect.expected_machine_target = Some(target);
                }
                if let Some(id) = observed_machine_id
                    && reconnect.expected_machine_id.is_none()
                {
                    reconnect.expected_machine_id = Some(id);
                }
                reconnect.expected_instance = terminal.labels.get(LABEL_INSTANCE).cloned();
                reconnect.expected_created_ms = Some(terminal.created_ms);
            }
            link.reconnect.clone()
        };
        let err_wrap = ConnectError::Attach;
        if !terminal.is_live() {
            // For a local terminal, show what it left on screen. For a remote
            // terminal, omit alias-routed history retrieval so a concurrent
            // alias rebind cannot display another host's terminal history.
            if spec.machine.is_none() {
                let last = self.client.read(&terminal.address, ATTACH_HISTORY).map_err(err_wrap)?;
                feeder.feed(last.trim_end().replace('\n', "\r\n").as_bytes());
            } else if let Some(last) = attach_info
                .as_ref()
                .and_then(|info| self.verified_run_history(info, &terminal.address))
            {
                feeder.feed(last.trim_end().replace('\n', "\r\n").as_bytes());
            } else {
                feeder.feed(b"\x1b[90m[Remote terminal ended; history omitted.]\x1b[0m\r\n");
            }
            feeder.exited(terminal.exit_code.map(|code| code as u32));
            return Ok(if created { ConnectOutcome::Created } else { ConnectOutcome::Reattached });
        }
        let outcome = match attach_info {
            Some(info) => self.attach_verified_address(
                &info,
                &terminal.address,
                size,
                false,
                backend,
                feeder,
            )?,
            None => return Ok(ConnectOutcome::Cancelled),
        };
        let _ = outcome;
        Ok(if created { ConnectOutcome::Created } else { ConnectOutcome::Reattached })
    }

    /// Re-verify host SSH target identity, permanent core ID, launch guard,
    /// and terminal instance/labels both before AND atomically on the bound
    /// attach channel (never calling `client.run`, and never painting output
    /// or flushing input until the bound channel's terminal identity is proven).
    fn reattach_existing_address(
        &self,
        info: &ReconnectInfo,
        address: &str,
        size: TermSize,
        backend: &HcBackend,
        feeder: &Feeder,
    ) -> Result<ConnectOutcome, ConnectError> {
        if backend.0.lock().released {
            return Ok(ConnectOutcome::Cancelled);
        }
        if let Some((counter, expected)) = &info.launch_guard
            && counter.load(std::sync::atomic::Ordering::SeqCst) != *expected
        {
            return Err(ConnectError::Attach(HcError::Refused {
                kind: "launch_invalidated".to_owned(),
                message: "Reconnect cancelled because host settings or credentials changed."
                    .to_owned(),
            }));
        }
        let labels = BTreeMap::from([(LABEL_TERMINAL.to_owned(), info.terminal_id.clone())]);
        let (found, machines) =
            self.client.list_with_machines(&labels).map_err(ConnectError::Attach)?;
        if let Some(machine) = info.machine.as_deref() {
            let Some(known) =
                machines.iter().find(|known| known.name == machine && known.is_connected())
            else {
                return Err(ConnectError::Attach(HcError::Unavailable(format!(
                    "SSH host {machine} is not connected."
                ))));
            };
            if info.expected_machine_target.as_deref() != Some(known.target.as_str())
                || info
                    .expected_machine_id
                    .as_deref()
                    .is_some_and(|want| known.id.is_empty() || known.id != want)
            {
                return Err(ConnectError::Attach(HcError::Refused {
                    kind: "target_changed".to_owned(),
                    message: format!("SSH target for {machine} changed; reconnect refused."),
                }));
            }
            if info.expected_instance.is_none() && info.expected_created_ms.is_none() {
                return Err(ConnectError::Attach(HcError::Refused {
                    kind: "target_changed".to_owned(),
                    message: format!(
                        "Cannot verify original terminal identity on {machine}; reconnect refused."
                    ),
                }));
            }
        }
        let Some(terminal) = found.into_iter().find(|terminal| {
            terminal.address == address
                && Self::matches_target(
                    terminal,
                    info.machine.as_deref(),
                    Some(&info.worktree),
                    Some(&info.kind),
                )
                && info.expected_instance.as_deref().is_none_or(|want| {
                    terminal.labels.get(LABEL_INSTANCE).map(String::as_str) == Some(want)
                })
                && info.expected_created_ms.is_none_or(|ts| terminal.created_ms == ts)
        }) else {
            return Err(ConnectError::Attach(HcError::Refused {
                kind: "not_found".to_owned(),
                message: "Original terminal is no longer present on the expected host; reconnect refused."
                    .to_owned(),
            }));
        };
        #[cfg(test)]
        if let Some(hook) = &info.before_attach_hook {
            hook();
        }
        if !terminal.is_live() {
            // For local finished terminals, read history safely from the local
            // core. For remote finished terminals, omit alias-routed
            // `client.read(alias/tN)` so a rebind between snapshot and read
            // can never display another host's terminal history.
            if info.machine.is_none() {
                let last = self
                    .client
                    .read(&terminal.address, ATTACH_HISTORY)
                    .map_err(ConnectError::Attach)?;
                feeder.feed(last.trim_end().replace('\n', "\r\n").as_bytes());
            } else {
                feeder.feed(b"\x1b[90m[Remote terminal ended; history omitted.]\x1b[0m\r\n");
            }
            feeder.exited(terminal.exit_code.map(|code| code as u32));
            return Ok(ConnectOutcome::Reattached);
        }
        self.attach_verified_address(info, &terminal.address, size, true, backend, feeder)
    }

    /// Re-query `herdr-core` with full host/target/machine-ID and terminal
    /// identity verification to check whether `address` finished between
    /// `terminal.run`/`list` and `terminal.attach`.
    /// What a script's terminal on another machine left on screen once it
    /// has ended: only for a [`RUN_KIND`] terminal, and only when the
    /// machine and the terminal are proven to be the ones it was started as
    /// both before and after the (alias-routed) read, so that an alias
    /// pointed elsewhere meanwhile never shows another host's output.
    fn verified_run_history(&self, info: &ReconnectInfo, address: &str) -> Option<String> {
        if info.kind != RUN_KIND {
            return None;
        }
        let before = self.verified_finished_terminal(info, address)?;
        let last = self.client.read(address, ATTACH_HISTORY).ok()?;
        let after = self.verified_finished_terminal(info, address)?;
        (before.created_ms == after.created_ms
            && before.labels.get(LABEL_INSTANCE) == after.labels.get(LABEL_INSTANCE))
        .then_some(last)
    }

    fn verified_finished_terminal(
        &self,
        info: &ReconnectInfo,
        address: &str,
    ) -> Option<HcTerminal> {
        if let Some((counter, expected)) = &info.launch_guard
            && counter.load(std::sync::atomic::Ordering::SeqCst) != *expected
        {
            return None;
        }
        let labels = BTreeMap::from([(LABEL_TERMINAL.to_owned(), info.terminal_id.clone())]);
        let (found, machines) = self.client.list_with_machines(&labels).ok()?;
        if let Some(machine) = info.machine.as_deref() {
            let host_ok = machines.iter().any(|known| {
                known.name == machine
                    && known.is_connected()
                    && info.expected_machine_target.as_deref() == Some(known.target.as_str())
                    && info
                        .expected_machine_id
                        .as_deref()
                        .is_none_or(|want| !known.id.is_empty() && known.id == want)
            });
            if !host_ok || (info.expected_instance.is_none() && info.expected_created_ms.is_none())
            {
                return None;
            }
        }
        found.into_iter().find(|terminal| {
            !terminal.is_live()
                && terminal.address == address
                && Self::matches_target(
                    terminal,
                    info.machine.as_deref(),
                    Some(&info.worktree),
                    Some(&info.kind),
                )
                && info.expected_instance.as_deref().is_none_or(|want| {
                    terminal.labels.get(LABEL_INSTANCE).map(String::as_str) == Some(want)
                })
                && info.expected_created_ms.is_none_or(|ts| terminal.created_ms == ts)
        })
    }

    /// Attach to an existing hosted terminal address using a gated sink and
    /// `attach_checked`, verifying the atomically returned bound terminal and
    /// host identity BEFORE releasing any paint bytes or flushing queued input.
    fn attach_verified_address(
        &self,
        info: &ReconnectInfo,
        address: &str,
        size: TermSize,
        resumed: bool,
        backend: &HcBackend,
        feeder: &Feeder,
    ) -> Result<ConnectOutcome, ConnectError> {
        let size = backend.0.lock().size.unwrap_or(size);
        let (sink, gate) = GatedSink::new(feeder.clone());
        let (attachment, bound) = match self.client.attach_checked(
            address,
            size.cols,
            size.rows,
            ATTACH_HISTORY,
            resumed,
            Box::new(sink),
        ) {
            Ok(pair) => pair,
            Err(attach_err) => {
                // If the process exited between `run`/`list` and `attach_checked`
                // (e.g. missing binary exiting 127 under load or SSH RTT), herdr-core
                // may reject attach on the finished terminal. Re-verify full identity
                // and deliver the real exit code rather than getting stuck on reconnect.
                if let Some(finished) = self.verified_finished_terminal(info, address) {
                    if backend.0.lock().released {
                        return Ok(ConnectOutcome::Cancelled);
                    }
                    if info.machine.is_none() {
                        if let Ok(last) = self.client.read(&finished.address, ATTACH_HISTORY) {
                            feeder.feed(last.trim_end().replace('\n', "\r\n").as_bytes());
                        }
                    } else if let Some(last) = self.verified_run_history(info, &finished.address) {
                        feeder.feed(last.trim_end().replace('\n', "\r\n").as_bytes());
                    } else {
                        feeder
                            .feed(b"\x1b[90m[Remote terminal ended; history omitted.]\x1b[0m\r\n");
                    }
                    feeder.exited(finished.exit_code.map(|code| code as u32));
                    return Ok(ConnectOutcome::Reattached);
                }
                return Err(ConnectError::Attach(attach_err));
            }
        };

        let reject = |gate: &GatedSinkHandle, attachment: Attachment, err: HcError| {
            gate.reject();
            attachment.detach();
            Err(ConnectError::Attach(err))
        };

        let identity_ok = bound.address == address
            && Self::matches_target(
                &bound,
                info.machine.as_deref(),
                Some(&info.worktree),
                Some(&info.kind),
            )
            && info.expected_instance.as_deref().is_none_or(|want| {
                bound.labels.get(LABEL_INSTANCE).map(String::as_str) == Some(want)
            })
            && info.expected_created_ms.is_none_or(|ts| bound.created_ms == ts)
            && (info.machine.is_none()
                || info.expected_instance.is_some()
                || info.expected_created_ms.is_some());
        if !identity_ok {
            return reject(
                &gate,
                attachment,
                HcError::Refused {
                    kind: "target_changed".to_owned(),
                    message: match info.machine.as_deref() {
                        Some(machine) => {
                            format!("SSH target for {machine} changed; reconnect refused.")
                        }
                        None => "Terminal identity changed; reconnect refused.".to_owned(),
                    },
                },
            );
        }
        if let Some(machine) = info.machine.as_deref() {
            let machines = match self.client.machines() {
                Ok(machines) => machines,
                Err(error) => return reject(&gate, attachment, error),
            };
            let host_ok = machines.iter().any(|known| {
                known.name == machine
                    && known.is_connected()
                    && info.expected_machine_target.as_deref() == Some(known.target.as_str())
                    && info
                        .expected_machine_id
                        .as_deref()
                        .is_none_or(|want| !known.id.is_empty() && known.id == want)
            });
            if !host_ok {
                return reject(
                    &gate,
                    attachment,
                    HcError::Refused {
                        kind: "target_changed".to_owned(),
                        message: format!("SSH target for {machine} changed; reconnect refused."),
                    },
                );
            }
        }

        if !bound.is_live() {
            if backend.0.lock().released {
                gate.reject();
                attachment.detach();
                return Ok(ConnectOutcome::Cancelled);
            }
            attachment.detach();
            gate.finish_exited(bound.exit_code.map(|code| code as u32));
            return Ok(ConnectOutcome::Reattached);
        }

        // Install the verified attachment and preserve input ordering under
        // `backend.0.lock()`, then RELEASE the lock BEFORE calling
        // `gate.approve()`: replaying buffered output into `feeder` can
        // synchronously emit `Event::PtyWrite` (e.g. DSR `\x1b[6n` replies),
        // which re-enters `HcBackend::write` and locks `backend.0`.
        let unused = {
            let mut link = backend.0.lock();
            if link.released {
                Some(attachment)
            } else {
                if let Some(latest) = link.size.filter(|latest| *latest != size) {
                    attachment.resize(latest.cols, latest.rows);
                }
                let queued = std::mem::take(&mut link.queued);
                link.overflow_notified = false;
                if !queued.is_empty() {
                    attachment.write(&queued);
                }
                link.attachment = Some(attachment);
                None
            }
        };
        if let Some(attachment) = unused {
            gate.reject();
            attachment.detach();
            return Ok(ConnectOutcome::Reattached);
        }
        gate.approve();
        Ok(ConnectOutcome::Reattached)
    }

    /// Wait until herdr-core has a line to another machine, saying why
    /// in the terminal while it has none. False if the tab went away
    /// first.
    fn await_machine(
        &self,
        machine: &str,
        expected_target: Option<&str>,
        launch_guard: Option<&(Arc<std::sync::atomic::AtomicU64>, u64)>,
        backend: &HcBackend,
        feeder: &Feeder,
    ) -> Result<bool, HcError> {
        let mut said: Option<String> = None;
        loop {
            // A view gone already asks nothing more.
            if backend.0.lock().released {
                return Ok(false);
            }
            if let Some((counter, expected)) = launch_guard
                && counter.load(std::sync::atomic::Ordering::SeqCst) != *expected
            {
                return Err(HcError::Refused {
                    kind: "launch_invalidated".into(),
                    message: "launch cancelled because host settings or credentials changed".into(),
                });
            }
            let machines = self.client.machines()?;
            let Some(found) = machines.into_iter().find(|known| known.name == machine) else {
                return Err(HcError::Refused {
                    kind: "machine_unknown".into(),
                    message: format!(
                        "{machine} is not one of the hosts any more. Add it again in Settings, SSH Hosts."
                    ),
                });
            };
            if let Some(want_target) = expected_target
                && found.target != want_target
            {
                return Err(HcError::Refused {
                    kind: "target_changed".into(),
                    message: format!("SSH target for {machine} changed before launch; aborted."),
                });
            }
            if found.is_connected() {
                if said.is_some() {
                    // Take the waiting line away again.
                    feeder.feed(b"\r\x1b[2K");
                }
                return Ok(true);
            }
            let saying = waiting_line(&found);
            if said.as_deref() != Some(saying.as_str()) {
                feeder.feed(format!("\r\x1b[2K\x1b[33m{saying}\x1b[0m").as_bytes());
                said = Some(saying);
            }
            std::thread::sleep(std::time::Duration::from_millis(1000));
        }
    }

    /// End a local tab's program, if it is still running.
    pub fn close(&self, terminal_id: &str) -> Result<(), HcError> {
        self.close_on(terminal_id, None, None)
    }

    /// End a tab's program strictly on `machine` (local when `None`, or a
    /// specific SSH machine when `Some`) and `worktree` (when given) so a
    /// colliding `tempest.terminal` label on another machine or worktree is
    /// never killed.
    pub fn close_on(
        &self,
        terminal_id: &str,
        machine: Option<&str>,
        worktree: Option<&str>,
    ) -> Result<(), HcError> {
        let labels = BTreeMap::from([(LABEL_TERMINAL.to_owned(), terminal_id.to_owned())]);
        for terminal in self.client.list_all(&labels)? {
            if Self::matches_target(&terminal, machine, worktree, None) {
                self.end(&terminal)?;
            }
        }
        Ok(())
    }

    /// End a terminal's program and forget its record. The record cannot go
    /// until the program has, which takes a moment after the kill.
    pub fn end(&self, terminal: &HcTerminal) -> Result<(), HcError> {
        if terminal.is_live() {
            self.client.kill(&terminal.address)?;
        }
        for _ in 0..40 {
            match self.client.remove(&terminal.address) {
                Ok(()) => return Ok(()),
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(50)),
            }
        }
        self.client.remove(&terminal.address)
    }

    /// Forget finished terminals no tab refers to any more. `kept` holds the
    /// terminal ids tabs still use.
    pub fn purge_finished(&self, kept: &dyn Fn(&str) -> bool) -> Result<usize, HcError> {
        let mut purged = 0;
        for terminal in self.client.list_all(&Self::ours())? {
            let referenced = terminal.labels.get(LABEL_TERMINAL).is_some_and(|id| kept(id));
            if !terminal.is_live() && !referenced {
                self.client.remove(&terminal.address)?;
                purged += 1;
            }
        }
        Ok(purged)
    }

    /// End every terminal of Tempest's on this machine. Returns how many
    /// there were. Those on other machines are left: they are there to
    /// keep running, and are ended one by one, by closing their tabs.
    pub fn close_all(&self) -> Result<usize, HcError> {
        let hosted = self.hosted()?;
        let here: Vec<&HcTerminal> =
            hosted.values().filter(|terminal| !is_remote(&terminal.address)).collect();
        for terminal in &here {
            self.end(terminal)?;
        }
        Ok(here.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    use tempest_hc::find_hc;

    /// A core of its own in a scratch state directory, stopped at the end.
    struct Scratch {
        host: SessionHost,
        _core: tempest_hc::ScratchCore,
        _state: tempfile::TempDir,
    }

    impl Scratch {
        fn start(name: &str) -> Option<Scratch> {
            let hc = find_hc(&std::env::var("PATH").unwrap_or_default())?;
            let state = tempfile::Builder::new().prefix("hc").tempdir_in("/tmp").unwrap();
            let session = format!("tt-{name}-{}", std::process::id());
            let core = tempest_hc::ScratchCore::start(&hc, &session, state.path()).unwrap();
            let host = SessionHost::from_client(core.connect().unwrap());
            Some(Scratch { host, _core: core, _state: state })
        }
    }

    fn spec(terminal_id: &str, script: &str) -> OpenSpec {
        OpenSpec {
            terminal_id: terminal_id.to_owned(),
            command: vec!["/bin/sh".into(), "-c".into(), script.into()],
            cwd: Some("/tmp".into()),
            env: BTreeMap::new(),
            worktree: "/ws/a".into(),
            kind: "shell".into(),
            labels: BTreeMap::new(),
            machine: None,
            restored: None,
            attach_only: false,
            expected_machine_id: None,
            expected_machine_target: None,
            launch_guard: None,
            pre_launch_lock: None,
        }
    }

    #[test]
    fn what_a_tab_last_showed_is_above_a_program_started_anew() {
        let Some(scratch) = Scratch::start("restored") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let host = &scratch.host;
        let mut started = spec(ID, "echo new-program; sleep 30");
        started.restored = Some("old-output-line\r\n".into());
        let (terminal, _events) = host.open(started.clone(), TermSize::new(100, 30));
        wait_for(&terminal, "new-program");
        let all = terminal.serialize(1000);
        let (old, new) = (all.find("old-output-line"), all.find("new-program"));
        assert!(old.is_some() && old < new, "{all:?}");
        assert!(all.contains("previous session restored"));
        drop(terminal);

        // Found running, it is the core's history that is shown, once.
        let (again, _events) = host.open(started, TermSize::new(100, 30));
        wait_for(&again, "new-program");
        assert_eq!(again.serialize(1000).matches("old-output-line").count(), 0);
    }

    /// A second core, reached through a script as another machine is
    /// through ssh. While `down` exists the script fails, as ssh does
    /// when the machine cannot be reached.
    struct Far {
        // Before `state`, so the core is stopped before its directory goes.
        _core: tempest_hc::ScratchCore,
        state: tempfile::TempDir,
        session: String,
    }

    impl Far {
        /// A far machine that `scratch`'s core reaches.
        fn new(name: &str, scratch: &Scratch) -> Far {
            let state = tempfile::Builder::new().prefix("hf").tempdir_in("/tmp").unwrap();
            let session = format!("tt-far-{name}-{}", std::process::id());
            let hc = find_hc(&std::env::var("PATH").unwrap_or_default()).unwrap();
            let _core =
                tempest_hc::ScratchCore::watch_far(&hc, &session, state.path(), &scratch._core);
            let far = Far { _core, state, session };
            let dir = far.state.path().display();
            let socket = tempest_hc::scratch_socket(far.state.path(), &far.session);
            let socket = socket.display();
            std::fs::write(
                far.state.path().join("link.sh"),
                format!(
                    "[ -e {dir}/down ] && exit 1\necho $$ > {dir}/link.pid\nunset XDG_RUNTIME_DIR HC_SOCKET HC_SESSION\n\
                     XDG_STATE_HOME={dir} HC_SOCKET={socket} exec sh -c \"$1\"\n"
                ),
            )
            .unwrap();
            far
        }

        fn via(&self) -> String {
            format!("sh {}", self.state.path().join("link.sh").display())
        }

        /// Reachable again; or out of reach, the line it had cut.
        fn reachable(&self, reachable: bool) {
            let flag = self.state.path().join("down");
            if reachable {
                let _ = std::fs::remove_file(flag);
                return;
            }
            std::fs::write(flag, "").unwrap();
            if let Ok(noted) = std::fs::read_to_string(self.state.path().join("link.pid")) {
                let pid = noted.trim();
                let _ = std::process::Command::new("pkill").args(["-P", pid]).status();
                let _ = std::process::Command::new("kill").arg(pid).status();
            }
        }
    }

    #[test]
    fn a_terminal_on_a_machine_out_of_reach_waits_and_starts_once() {
        let Some(scratch) = Scratch::start("far") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let host = &scratch.host;
        let far = Far::new("wait", &scratch);
        host.client().add_machine_via(&far.via(), "box", Some(&far.session)).unwrap();
        let connected = |host: &SessionHost| {
            host.client().machines().unwrap().first().is_some_and(tempest_hc::Machine::is_connected)
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        while !connected(host) {
            assert!(Instant::now() < deadline, "the machine never connected");
            std::thread::sleep(Duration::from_millis(50));
        }

        let mut remote = spec(ID, "echo started-there; sleep 30");
        remote.machine = Some("box".into());
        remote.worktree = "ssh://box/tmp".into();
        let (terminal, _events) = host.open(remote.clone(), TermSize::new(100, 30));
        wait_for(&terminal, "started-there");
        let there = host.hosted().unwrap();
        assert!(there[ID].address.starts_with("box/"), "{}", there[ID].address);
        drop(terminal);

        // The line goes. A view of the same tab says it is waiting, and
        // does not take the terminal's absence from the list to mean that
        // its program must be started again.
        far.reachable(false);
        let deadline = Instant::now() + Duration::from_secs(20);
        while connected(host) {
            assert!(Instant::now() < deadline, "the machine never went out of reach");
            std::thread::sleep(Duration::from_millis(50));
        }
        let mut second = remote;
        second.command = vec!["/bin/sh".into(), "-c".into(), "echo STARTED-TWICE; sleep 30".into()];
        let (waiting, _events) = host.open(second, TermSize::new(100, 30));
        wait_for(&waiting, "Waiting");

        far.reachable(true);
        let _ = host.client().connect_machine("box");
        wait_for(&waiting, "started-there");
        let snapshot = waiting.snapshot();
        assert!(!snapshot.runs.iter().any(|run| run.text.contains("STARTED-TWICE")));
        assert!(!snapshot.runs.iter().any(|run| run.text.contains("Waiting")));
        assert_eq!(host.hosted().unwrap().len(), 1);
    }

    #[test]
    fn a_machine_no_longer_known_is_an_error_not_a_wait() {
        let Some(scratch) = Scratch::start("gone") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let mut remote = spec(ID, "echo never; sleep 30");
        remote.machine = Some("nowhere".into());
        let (terminal, _events) = scratch.host.open(remote, TermSize::new(100, 30));
        wait_for(&terminal, "hosts");
    }

    fn wait_for(terminal: &Terminal, needle: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let snapshot = terminal.snapshot();
            if snapshot.runs.iter().any(|run| run.text.contains(needle)) {
                return;
            }
            let text: Vec<&str> = snapshot.runs.iter().map(|run| run.text.as_str()).collect();
            assert!(Instant::now() < deadline, "never saw {needle:?} in {text:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    const ID: &str = "11111111-2222-3333-4444-555555555555";

    #[test]
    fn two_views_opened_at_once_start_one_terminal() {
        let Some(scratch) = Scratch::start("twice") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let host = &scratch.host;
        let views: Vec<_> = (0..4)
            .map(|_| host.open(spec(ID, "echo one-program; sleep 30"), TermSize::new(80, 24)))
            .collect();
        for (view, _events) in &views {
            wait_for(view, "one-program");
        }
        let started = host.client().list_all(&BTreeMap::new()).unwrap();
        assert_eq!(started.len(), 1, "{started:?}");
        host.close(ID).unwrap();
    }

    #[test]
    fn a_terminal_survives_its_view_and_comes_back_with_its_screen() {
        let Some(scratch) = Scratch::start("survive") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let host = &scratch.host;
        let script =
            "printf '\\033[31mred-before\\033[0m\\n'; read line; echo \"got-$line\"; sleep 30";
        let (terminal, _events) = host.open(spec(ID, script), TermSize::new(100, 30));
        // Typed at once, before the attach can have completed: it is held and sent.
        terminal.write(b"early\n");
        wait_for(&terminal, "got-early");

        let hosted = host.hosted().unwrap();
        assert_eq!(hosted.len(), 1);
        assert_eq!(hosted[ID].labels[LABEL_WORKTREE], "/ws/a");
        assert_eq!(hosted[ID].labels[LABEL_KIND], "shell");
        let pid = hosted[ID].pid;

        // The view goes away, as when its tab is hidden or the app quits.
        drop(terminal);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(host.hosted().unwrap()[ID].pid, pid, "the program ran on");

        // A new view of the same tab finds the same process, with its
        // screen repainted in colour. The command is not run again.
        let (again, _events) =
            host.open(spec(ID, "echo WRONG-PROGRAM; sleep 30"), TermSize::new(100, 30));
        wait_for(&again, "got-early");
        let snapshot = again.snapshot();
        let red = snapshot.runs.iter().find(|run| run.text == "red-before").expect("the red run");
        assert_eq!(red.style.fg, crate::palette::default_indexed(1));
        assert!(!snapshot.runs.iter().any(|run| run.text.contains("WRONG-PROGRAM")));
        assert_eq!(host.hosted().unwrap().len(), 1);

        host.close(ID).unwrap();
        host.close(ID).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !host.hosted().unwrap().is_empty() {
            assert!(Instant::now() < deadline, "the terminal never ended");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn exit_and_resize_reach_the_view() {
        let Some(scratch) = Scratch::start("exit") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let host = &scratch.host;
        // Polled rather than trapped: bash 5 (Linux's /bin/sh) runs a WINCH
        // trap only once `read` returns.
        let script = "s=$(stty size); echo ready; \
                      while [ \"$(stty size)\" = \"$s\" ]; do sleep 0.05; done; \
                      stty size; read line; exit 3";
        let (terminal, events) = host.open(spec(ID, script), TermSize::new(100, 30));
        wait_for(&terminal, "ready");
        terminal.resize(TermSize::new(132, 50));
        // Runs split at blanks, so look for the new width alone.
        wait_for(&terminal, "132");
        terminal.write(b"\n");
        let exit = futures::executor::block_on(async {
            use futures::StreamExt;
            let mut events = events;
            loop {
                match events.next().await {
                    Some(TerminalEvent::Exit(code)) => break code,
                    Some(_) => {}
                    None => panic!("the event stream ended without an exit"),
                }
            }
        });
        assert_eq!(exit, Some(3));
    }

    #[test]
    fn a_program_that_ended_while_hidden_shows_its_last_screen() {
        let Some(scratch) = Scratch::start("hidden") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let host = &scratch.host;
        let (terminal, _events) =
            host.open(spec(ID, "echo last-words; read line; exit 7"), TermSize::new(100, 30));
        wait_for(&terminal, "last-words");
        // Hide it, then let the program end with nobody attached.
        drop(terminal);
        let address = host.hosted().unwrap()[ID].address.clone();
        host.client()
            .call("terminal.keys", serde_json::json!({ "terminal": address, "keys": ["enter"] }))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !host.hosted().unwrap().is_empty() {
            assert!(Instant::now() < deadline, "the program never ended");
            std::thread::sleep(Duration::from_millis(20));
        }

        // Shown again: its final output and exit code, not a new program.
        let (again, events) =
            host.open(spec(ID, "echo WRONG-PROGRAM; sleep 30"), TermSize::new(100, 30));
        wait_for(&again, "last-words");
        let exit = futures::executor::block_on(async {
            use futures::StreamExt;
            let mut events = events;
            loop {
                match events.next().await {
                    Some(TerminalEvent::Exit(code)) => break code,
                    Some(_) => {}
                    None => panic!("no exit was reported"),
                }
            }
        });
        assert_eq!(exit, Some(7));

        // A finished terminal no tab uses is cleared away; one in use is kept.
        assert_eq!(host.purge_finished(&|id| id == ID).unwrap(), 0);
        assert_eq!(host.purge_finished(&|_| false).unwrap(), 1);
        assert!(host.client().list_all(&BTreeMap::new()).unwrap().is_empty());
    }

    #[test]
    fn a_program_is_not_started_again_when_the_terminals_cannot_be_told() {
        use tempest_hc::{HcClient, Spoilt};

        let Some(scratch) = Scratch::start("untold") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let (terminal, _events) =
            scratch.host.open(spec(ID, "echo started; sleep 30"), TermSize::new(100, 30));
        wait_for(&terminal, "started");

        let socket = scratch
            ._core
            .spoiling_answers(|method| (method == "terminal.list").then_some(Spoilt::Unreadable));
        let host = SessionHost::from_client(HcClient::connect_socket(&socket).unwrap());
        let (again, _events) =
            host.open(spec(ID, "echo STARTED-TWICE; sleep 30"), TermSize::new(100, 30));
        // It says why: herdr-core did not say which terminals there are.
        wait_for(&again, "terminals");
        assert_eq!(scratch.host.client().list_all(&BTreeMap::new()).unwrap().len(), 1);
    }

    #[test]
    fn a_program_that_cannot_start_says_so() {
        let Some(scratch) = Scratch::start("fail") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let mut bad = spec(ID, "true");
        bad.command = vec!["/definitely/not/a/program".into()];
        let (terminal, _events) = scratch.host.open(bad, TermSize::new(100, 30));
        let deadline = Instant::now() + Duration::from_secs(10);
        while terminal.snapshot().runs.is_empty() {
            assert!(Instant::now() < deadline, "no message appeared");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn hiding_connecting_view_while_offline_does_not_emit_started_and_reopen_starts_once() {
        let Some(scratch) = Scratch::start("off") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let host = &scratch.host;
        let far = Far::new("off", &scratch);
        host.client().add_machine_via(&far.via(), "box", Some(&far.session)).unwrap();
        let connected = |host: &SessionHost| {
            host.client()
                .machines()
                .unwrap()
                .iter()
                .any(|machine| machine.name == "box" && machine.is_connected())
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        while !connected(host) {
            assert!(Instant::now() < deadline, "the machine never connected");
            std::thread::sleep(Duration::from_millis(50));
        }

        // Take the remote host offline before launching the agent tab.
        far.reachable(false);
        let deadline = Instant::now() + Duration::from_secs(20);
        while connected(host) {
            assert!(Instant::now() < deadline, "the machine never went offline");
            std::thread::sleep(Duration::from_millis(50));
        }

        let mut remote = spec(ID, "echo prompt-delivered; sleep 30");
        remote.machine = Some("box".into());
        remote.worktree = "ssh://box/tmp".into();
        let (waiting, mut events1) = host.open(remote.clone(), TermSize::new(100, 30));
        wait_for(&waiting, "Waiting");

        // Hide the tab while still waiting for the offline host: cancels cleanly
        // without emitting Started or SpawnFailed, and creates no remote terminal.
        drop(waiting);
        std::thread::sleep(Duration::from_millis(150));
        let mut saw_started = false;
        let mut saw_spawn_failed = false;
        while let Ok(ev) = events1.try_recv() {
            match ev {
                TerminalEvent::Started => saw_started = true,
                TerminalEvent::SpawnFailed(_) => saw_spawn_failed = true,
                _ => {}
            }
        }
        assert!(!saw_started, "cancelled wait must not emit Started");
        assert!(!saw_spawn_failed, "cancelled wait must not emit SpawnFailed");

        // Bring the host back online and reopen with the preserved prompt command:
        // creates the terminal once and emits Started.
        far.reachable(true);
        let _ = host.client().connect_machine("box");
        let (reopened, mut events2) = host.open(remote, TermSize::new(100, 30));
        wait_for(&reopened, "prompt-delivered");
        let mut started_count = 0usize;
        while let Ok(ev) = events2.try_recv() {
            if matches!(ev, TerminalEvent::Started) {
                started_count += 1;
            }
        }
        assert_eq!(started_count, 1, "reopened creation must emit Started once");
        assert_eq!(host.hosted().unwrap().len(), 1);
    }

    #[test]
    fn attach_failure_after_create_preserves_started_without_spawn_failed_or_exit() {
        let backend = HcBackend::default();
        let (terminal, feeder, mut events) =
            Terminal::with_backend(TermSize::new(80, 24), 0, Box::new(backend.clone()));

        // Simulate `client.run` succeeding (emitting Started), then `client.attach` failing.
        feeder.started();
        apply_connect_result(
            Err(ConnectError::Attach(HcError::Unavailable("attach stream dropped".into()))),
            &backend,
            &feeder,
        );

        let mut saw_started = false;
        let mut saw_spawn_failed = false;
        let mut saw_exit = false;
        while let Ok(ev) = events.try_recv() {
            match ev {
                TerminalEvent::Started => saw_started = true,
                TerminalEvent::SpawnFailed(_) => saw_spawn_failed = true,
                TerminalEvent::Exit(_) => saw_exit = true,
                _ => {}
            }
        }
        assert!(saw_started);
        assert!(!saw_spawn_failed, "attach failure after create must not emit SpawnFailed");
        assert!(!saw_exit, "attach failure after create must not emit fake Exit");
        assert!(backend.0.lock().attach_failed);
        let snapshot = terminal.snapshot();
        let text: Vec<&str> = snapshot.runs.iter().map(|run| run.text.as_str()).collect();
        let joined = text.join(" ");
        assert!(joined.contains("attach stream dropped"), "{joined}");
        assert!(joined.contains("Press Enter to reconnect"), "{joined}");

        // Typing ordinary input after a failed attach must NOT accumulate in `queued`.
        terminal.write(b"abc123");
        assert!(backend.0.lock().queued.is_empty());
    }

    #[test]
    fn typing_after_failed_attach_is_rejected_and_enter_reconnects_to_same_process() {
        let Some(scratch) = Scratch::start("reatt") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let host = &scratch.host;
        let script = "echo alive-initial; read line; echo \"got-$line\"; sleep 30";
        let (first, _events) = host.open(spec(ID, script), TermSize::new(100, 30));
        wait_for(&first, "alive-initial");
        let pid = host.hosted().unwrap()[ID].pid;
        let address = host.hosted().unwrap()[ID].address.clone();
        drop(first);

        // Construct a view in the failed-attach state for the same already-running process.
        let backend = HcBackend::default();
        backend.0.lock().size = Some(TermSize::new(100, 30));
        backend.0.lock().attached_address = Some(address);
        let (terminal, feeder, _events) =
            Terminal::with_backend(TermSize::new(100, 30), 0, Box::new(backend.clone()));
        backend.0.lock().reconnect = Some(ReconnectInfo {
            host: host.clone(),
            feeder: feeder.clone(),
            terminal_id: ID.to_owned(),
            worktree: "/ws/a".to_owned(),
            kind: "shell".to_owned(),
            machine: None,
            expected_machine_target: None,
            expected_machine_id: None,
            expected_instance: None,
            expected_created_ms: None,
            launch_guard: None,
            before_attach_hook: None,
        });
        apply_connect_result(
            Err(ConnectError::Attach(HcError::Unavailable("temporary attach error".into()))),
            &backend,
            &feeder,
        );

        // Ordinary keystrokes are rejected while disconnected (queue stays empty).
        terminal.write(b"dropped-before-reconnect");
        assert!(backend.0.lock().queued.is_empty());
        assert!(backend.0.lock().attach_failed);

        // Pressing Enter reconnects to the SAME process (same PID, no duplicate run).
        terminal.write(b"\r");
        wait_for(&terminal, "alive-initial");
        assert_eq!(host.hosted().unwrap().len(), 1);
        assert_eq!(host.hosted().unwrap()[ID].pid, pid);

        // Live input now reaches the reconnected process.
        terminal.write(b"after-retry\n");
        wait_for(&terminal, "got-after-retry");
        host.close(ID).unwrap();
    }

    #[test]
    fn attach_retry_after_terminal_removal_never_launches_command_twice() {
        let Some(scratch) = Scratch::start("rmatt") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let host = &scratch.host;
        let (first, _events) = host.open(spec(ID, "echo initial; sleep 30"), TermSize::new(80, 24));
        wait_for(&first, "initial");
        let address = host.hosted().unwrap()[ID].address.clone();
        drop(first);

        // Remove the terminal before the user retries attachment.
        host.close(ID).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !host.hosted().unwrap().is_empty() {
            assert!(Instant::now() < deadline, "terminal was not removed");
            std::thread::sleep(Duration::from_millis(20));
        }

        let backend = HcBackend::default();
        backend.0.lock().size = Some(TermSize::new(80, 24));
        backend.0.lock().attached_address = Some(address);
        let (terminal, feeder, _events) =
            Terminal::with_backend(TermSize::new(80, 24), 0, Box::new(backend.clone()));
        backend.0.lock().reconnect = Some(ReconnectInfo {
            host: host.clone(),
            feeder: feeder.clone(),
            terminal_id: ID.to_owned(),
            worktree: "/ws/a".to_owned(),
            kind: "shell".to_owned(),
            machine: None,
            expected_machine_target: None,
            expected_machine_id: None,
            expected_instance: None,
            expected_created_ms: None,
            launch_guard: None,
            before_attach_hook: None,
        });
        apply_connect_result(
            Err(ConnectError::Attach(HcError::Unavailable("initial attach failed".into()))),
            &backend,
            &feeder,
        );

        // Pressing Enter tries to reattach ONLY to the retained address; it must NOT
        // run a second copy of the command.
        terminal.write(b"\r");
        wait_for(&terminal, "Reconnecting");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !backend.0.lock().attach_failed {
            assert!(Instant::now() < deadline, "reattach attempt did not settle");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            host.hosted().unwrap().is_empty(),
            "attach retry must never re-launch a removed terminal"
        );
    }

    #[test]
    fn pre_attach_paste_straddling_limit_is_rejected_atomically_and_notifies_user() {
        let backend = HcBackend::default();
        let (terminal, feeder, _events) =
            Terminal::with_backend(TermSize::new(80, 24), 0, Box::new(backend.clone()));
        backend.0.lock().feeder = Some(feeder);

        // Fill queue to within 10 bytes of MAX_QUEUED_INPUT.
        let fill = vec![b'a'; MAX_QUEUED_INPUT - 10];
        terminal.write(&fill);
        assert_eq!(backend.0.lock().queued.len(), MAX_QUEUED_INPUT - 10);

        // Send a 30-byte bracketed paste that straddles the cap: must be rejected as
        // a whole unit (0 bytes appended) so no partial `\x1b[200~` without `\x1b[201~`
        // is ever forwarded, and a buffer-full notice must be painted.
        let paste = b"\x1b[200~012345678901234567\x1b[201~";
        assert!(paste.len() > 10);
        terminal.write(paste);
        assert_eq!(
            backend.0.lock().queued.len(),
            MAX_QUEUED_INPUT - 10,
            "straddling paste must not append a partial prefix"
        );
        let snapshot = terminal.snapshot();
        let joined =
            snapshot.runs.iter().map(|run| run.text.as_str()).collect::<Vec<_>>().join(" ");
        assert!(joined.contains("Input buffer full"), "{joined}");
    }

    #[test]
    fn matches_target_scopes_lookup_and_close_to_machine_worktree_and_kind() {
        let mk = |address: &str, worktree: &str, kind: &str| {
            serde_json::from_value::<HcTerminal>(serde_json::json!({
                "address": address,
                "state": "live",
                "labels": {
                    LABEL_WORKTREE: worktree,
                    LABEL_KIND: kind,
                },
            }))
            .unwrap()
        };
        let local = mk("t1", "/local/repo", "pi");
        let remote_a = mk("box-a/t1", "ssh://box-a/repo", "pi");
        let remote_b = mk("box-b/t1", "ssh://box-b/repo", "claude");

        assert!(SessionHost::matches_target(&local, None, Some("/local/repo"), Some("pi")));
        assert!(!SessionHost::matches_target(&remote_a, None, None, None));
        assert!(SessionHost::matches_target(
            &remote_a,
            Some("box-a"),
            Some("ssh://box-a/repo"),
            Some("pi")
        ));
        assert!(!SessionHost::matches_target(&remote_a, Some("box-b"), None, None));
        assert!(!SessionHost::matches_target(&local, Some("box-a"), None, None));
        assert!(!SessionHost::matches_target(
            &remote_b,
            Some("box-b"),
            Some("ssh://box-b/repo"),
            Some("pi")
        ));

        // Finding 13: a stray terminal-editor (`kind == "editor"`) adopted as a
        // `PaneTabKind::Shell` (`expected_kind == "shell"`) still attaches cleanly.
        let editor = mk("t2", "/local/repo", "editor");
        assert!(SessionHost::matches_target(&editor, None, Some("/local/repo"), Some("shell")));
        let remote_editor = mk("box-a/t2", "ssh://box-a/repo", "editor");
        assert!(SessionHost::matches_target(
            &remote_editor,
            Some("box-a"),
            Some("ssh://box-a/repo"),
            Some("shell")
        ));
        assert!(!SessionHost::matches_target(&editor, None, Some("/local/repo"), Some("claude")));

        // Finding 1: valid_remote_ownership rejects remote terminals claiming
        // a local worktree or a different SSH machine.
        let spoofed_local = mk("box-a/t9", "/local/repo", "claude");
        let spoofed_other_host = mk("box-a/t10", "ssh://box-b/repo", "claude");
        assert!(SessionHost::valid_remote_ownership(&local));
        assert!(SessionHost::valid_remote_ownership(&remote_a));
        assert!(!SessionHost::valid_remote_ownership(&spoofed_local));
        assert!(!SessionHost::valid_remote_ownership(&spoofed_other_host));
    }

    #[test]
    fn remote_launch_aborts_before_run_on_target_change_or_revoked_guard() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let Some(scratch) = Scratch::start("guard") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let host = &scratch.host;
        let far = Far::new("guard", &scratch);
        host.client().add_machine_via(&far.via(), "box", Some(&far.session)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while !host
            .client()
            .machines()
            .unwrap()
            .first()
            .is_some_and(tempest_hc::Machine::is_connected)
        {
            assert!(Instant::now() < deadline, "machine never connected");
            std::thread::sleep(Duration::from_millis(50));
        }

        // 1. Wrong expected_machine_target aborts without spawning anything on the host.
        let mut wrong_target = spec("guard-target-id", "echo SHOULD_NOT_RUN; sleep 30");
        wrong_target.machine = Some("box".into());
        wrong_target.worktree = "ssh://box/tmp".into();
        wrong_target.expected_machine_target = Some("wrong@other-host".into());
        let (t1, _e1) = host.open(wrong_target, TermSize::new(100, 30));
        wait_for(&t1, "aborted.");
        assert!(host.hosted().unwrap().is_empty());

        // 2. Bumping launch_guard while waiting on a disconnected machine aborts
        //    before run even after the machine comes back.
        let actual_target = host.client().machines().unwrap()[0].target.clone();
        far.reachable(false);
        let deadline = Instant::now() + Duration::from_secs(20);
        while host
            .client()
            .machines()
            .unwrap()
            .first()
            .is_some_and(tempest_hc::Machine::is_connected)
        {
            assert!(Instant::now() < deadline, "machine never disconnected");
            std::thread::sleep(Duration::from_millis(50));
        }
        let guard = Arc::new(AtomicU64::new(7));
        let mut guarded = spec("guard-revoke-id", "echo SHOULD_NOT_RUN_2; sleep 30");
        guarded.machine = Some("box".into());
        guarded.worktree = "ssh://box/tmp".into();
        guarded.expected_machine_target = Some(actual_target);
        guarded.launch_guard = Some((guard.clone(), 7));
        let (t2, _e2) = host.open(guarded, TermSize::new(100, 30));
        wait_for(&t2, "Waiting");
        // Revoke consent while disconnected.
        guard.store(8, Ordering::SeqCst);
        wait_for(&t2, "cancelled");
        far.reachable(true);
        let _ = host.client().connect_machine("box");
        assert!(host.hosted().unwrap().is_empty());
    }

    #[test]
    fn attach_retry_refuses_rebound_ssh_alias_with_same_short_address() {
        let Some(scratch) = Scratch::start("rbnd") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let host = &scratch.host;
        let far1 = Far::new("f1", &scratch);
        let far2 = Far::new("f2", &scratch);
        let wait_connected = |host: &SessionHost, want_target: &str| {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !host
                .client()
                .machines()
                .unwrap()
                .iter()
                .any(|m| m.name == "box" && m.is_connected() && m.target == want_target)
            {
                assert!(Instant::now() < deadline, "machine box never connected to {want_target}");
                std::thread::sleep(Duration::from_millis(50));
            }
        };

        // 1. Connect alias `box` to `far1` and start the original remote terminal.
        host.client().add_machine_via(&far1.via(), "box", Some(&far1.session)).unwrap();
        let target1 = far1.via();
        wait_connected(host, &target1);

        let mut remote = spec(ID, "echo ORIGINAL_HOST; sleep 30");
        remote.machine = Some("box".into());
        remote.worktree = "ssh://box/tmp".into();
        remote.kind = "claude".into();
        remote.expected_machine_target = Some(target1.clone());
        let (first, _events) = host.open(remote, TermSize::new(100, 30));
        wait_for(&first, "ORIGINAL_HOST");
        let orig_term = host.hosted().unwrap()[ID].clone();
        let original_address = orig_term.address.clone();
        let original_instance = orig_term.labels.get(LABEL_INSTANCE).cloned();
        let original_created_ms = orig_term.created_ms;
        let target1_id = host
            .client()
            .machines()
            .unwrap()
            .into_iter()
            .find(|m| m.name == "box")
            .map(|m| m.id)
            .filter(|id| !id.is_empty());
        drop(first);

        // 2. Construct a view in failed-attach state pinned to `far1`'s target.
        let backend = HcBackend::default();
        backend.0.lock().size = Some(TermSize::new(100, 30));
        backend.0.lock().attached_address = Some(original_address.clone());
        let (terminal, feeder, _events) =
            Terminal::with_backend(TermSize::new(100, 30), 0, Box::new(backend.clone()));
        backend.0.lock().reconnect = Some(ReconnectInfo {
            host: host.clone(),
            feeder: feeder.clone(),
            terminal_id: ID.to_owned(),
            worktree: "ssh://box/tmp".to_owned(),
            kind: "claude".to_owned(),
            machine: Some("box".to_owned()),
            expected_machine_target: Some(target1),
            expected_machine_id: target1_id,
            expected_instance: original_instance,
            expected_created_ms: Some(original_created_ms),
            launch_guard: None,
            before_attach_hook: None,
        });
        apply_connect_result(
            Err(ConnectError::Attach(HcError::Unavailable("initial attach dropped".into()))),
            &backend,
            &feeder,
        );

        // 3. Rebind SSH alias `box` to a completely different host (`far2`) and
        //    create a terminal on `far2` that gets the exact same short address
        //    (`box/t1`) and even matching labels.
        host.client().remove_machine("box").unwrap();
        let target2 = far2.via();
        host.client().add_machine_via(&target2, "box", Some(&far2.session)).unwrap();
        wait_connected(host, &target2);

        let mut decoy = spec(ID, "echo WRONG_HOST; read line; echo \"LEAKED-$line\"; sleep 30");
        decoy.machine = Some("box".into());
        decoy.worktree = "ssh://box/tmp".into();
        decoy.kind = "claude".into();
        decoy.expected_machine_target = Some(target2);
        let (decoy_term, _decoy_events) = host.open(decoy, TermSize::new(100, 30));
        wait_for(&decoy_term, "WRONG_HOST");
        let decoy_address = host.hosted().unwrap()[ID].address.clone();
        assert_eq!(
            decoy_address, original_address,
            "regression requires the replacement host to reuse the same short address"
        );

        // 4. Pressing Enter to retry attachment must FAIL CLOSED on SSH target
        //    mismatch and must never attach or deliver subsequent input to `far2`.
        terminal.write(b"\r");
        wait_for(&terminal, "refused.");
        assert!(backend.0.lock().attach_failed);
        assert!(backend.0.lock().attachment.is_none());

        terminal.write(b"secret-input\n");
        std::thread::sleep(Duration::from_millis(150));
        let orig_text = terminal
            .snapshot()
            .runs
            .iter()
            .map(|run| run.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            orig_text.contains("SSH target for box changed; reconnect refused."),
            "unexpected reconnect message: {orig_text}"
        );
        assert!(
            !orig_text.contains("WRONG_HOST"),
            "must never attach to rebound host: {orig_text}"
        );
        let decoy_text = decoy_term
            .snapshot()
            .runs
            .iter()
            .map(|run| run.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            !decoy_text.contains("LEAKED-secret-input"),
            "input must never reach rebound host: {decoy_text}"
        );
    }

    #[test]
    fn attach_retry_refuses_rebound_ssh_alias_between_validation_and_attach() {
        let Some(scratch) = Scratch::start("rb2") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let host = &scratch.host;
        let far1 = Far::new("g1", &scratch);
        let far2 = Far::new("g2", &scratch);
        let wait_connected = |client: &HcClient, want_target: &str| {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !client
                .machines()
                .unwrap()
                .iter()
                .any(|m| m.name == "box" && m.is_connected() && m.target == want_target)
            {
                assert!(Instant::now() < deadline, "machine box never connected to {want_target}");
                std::thread::sleep(Duration::from_millis(50));
            }
        };

        // 1. Connect `box` -> `far1`, create the original remote terminal, and
        //    capture its exact address, instance nonce, created_ms, and core ID.
        host.client().add_machine_via(&far1.via(), "box", Some(&far1.session)).unwrap();
        let target1 = far1.via();
        wait_connected(host.client(), &target1);
        let target1_id = host
            .client()
            .machines()
            .unwrap()
            .into_iter()
            .find(|m| m.name == "box")
            .map(|m| m.id)
            .filter(|id| !id.is_empty());

        let mut remote = spec(ID, "echo ORIGINAL_HOST; sleep 30");
        remote.machine = Some("box".into());
        remote.worktree = "ssh://box/tmp".into();
        remote.kind = "claude".into();
        remote.expected_machine_target = Some(target1.clone());
        let (first, _events) = host.open(remote, TermSize::new(100, 30));
        wait_for(&first, "ORIGINAL_HOST");
        let orig_term = host.hosted().unwrap()[ID].clone();
        let original_address = orig_term.address.clone();
        let original_instance = orig_term.labels.get(LABEL_INSTANCE).cloned();
        let original_created_ms = orig_term.created_ms;
        assert!(original_instance.is_some(), "hosted creation must stamp tempest.instance");
        drop(first);

        // 2. Prepare a hook that rebinds `box` from `far1` to `far2` RIGHT AFTER
        //    `reattach_existing_address`'s `list_with_machines` pre-check passes
        //    and BEFORE `attach_checked` runs, spawning a decoy terminal on `far2`
        //    with the EXACT SAME short address and identical worktree/kind/id labels.
        let hook_host = host.clone();
        let target2 = far2.via();
        let far2_session = far2.session.clone();
        let decoy_holder: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let decoy_holder_hook = Arc::clone(&decoy_holder);
        let original_address_check = original_address.clone();
        let rebind_hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            hook_host.client().remove_machine("box").unwrap();
            hook_host.client().add_machine_via(&target2, "box", Some(&far2_session)).unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            while !hook_host
                .client()
                .machines()
                .unwrap()
                .iter()
                .any(|m| m.name == "box" && m.is_connected() && m.target == target2)
            {
                assert!(Instant::now() < deadline, "box never connected to far2 in hook");
                std::thread::sleep(Duration::from_millis(25));
            }
            let decoy = hook_host
                .client()
                .run(RunParams {
                    argv: vec![
                        "/bin/sh".into(),
                        "-c".into(),
                        "echo WRONG_HOST; read line; echo \"LEAKED-$line\"; sleep 30".into(),
                    ],
                    cwd: Some("/tmp".into()),
                    env: BTreeMap::new(),
                    labels: BTreeMap::from([
                        (LABEL_OWNER.to_owned(), "1".to_owned()),
                        (LABEL_TERMINAL.to_owned(), ID.to_owned()),
                        (LABEL_WORKTREE.to_owned(), "ssh://box/tmp".to_owned()),
                        (LABEL_KIND.to_owned(), "claude".to_owned()),
                    ]),
                    cols: 100,
                    rows: 30,
                    on: Some("box".into()),
                })
                .unwrap();
            assert_eq!(
                decoy.address, original_address_check,
                "hook decoy must reuse the exact short address"
            );
            *decoy_holder_hook.lock() = Some(decoy.address);
        });

        // 3. Put the terminal in failed-attach state with queued bytes waiting
        //    and press Enter to trigger retry.
        let backend = HcBackend::default();
        backend.0.lock().size = Some(TermSize::new(100, 30));
        backend.0.lock().attached_address = Some(original_address);
        let (terminal, feeder, _events) =
            Terminal::with_backend(TermSize::new(100, 30), 0, Box::new(backend.clone()));
        backend.0.lock().reconnect = Some(ReconnectInfo {
            host: host.clone(),
            feeder: feeder.clone(),
            terminal_id: ID.to_owned(),
            worktree: "ssh://box/tmp".to_owned(),
            kind: "claude".to_owned(),
            machine: Some("box".to_owned()),
            expected_machine_target: Some(target1),
            expected_machine_id: target1_id,
            expected_instance: original_instance,
            expected_created_ms: Some(original_created_ms),
            launch_guard: None,
            before_attach_hook: Some(rebind_hook),
        });
        apply_connect_result(
            Err(ConnectError::Attach(HcError::Unavailable("initial attach dropped".into()))),
            &backend,
            &feeder,
        );
        // Also verify even queued pre-attach bytes (if any existed) never flush
        // to the rebound host!
        backend.0.lock().queued.extend_from_slice(b"queued-secret\n");

        terminal.write(b"\r");
        wait_for(&terminal, "refused.");
        assert!(backend.0.lock().attach_failed);
        assert!(backend.0.lock().attachment.is_none());

        terminal.write(b"typed-secret\n");
        std::thread::sleep(Duration::from_millis(150));
        let orig_text = terminal
            .snapshot()
            .runs
            .iter()
            .map(|run| run.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            !orig_text.contains("WRONG_HOST"),
            "gated sink must block all output from rebound host: {orig_text}"
        );
        let decoy_addr = decoy_holder.lock().clone().expect("hook must have run");
        let decoy_screen = host.client().read(&decoy_addr, 30).unwrap_or_default();
        assert!(
            !decoy_screen.contains("LEAKED-queued-secret")
                && !decoy_screen.contains("LEAKED-typed-secret"),
            "no queued or typed input may reach rebound host: {decoy_screen:?}"
        );
    }

    #[test]
    fn attach_approval_replaying_dsr_query_does_not_deadlock_and_input_progresses() {
        let Some(scratch) = Scratch::start("dsr") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let host = &scratch.host;
        // Start a process that emits a DSR cursor-position query (`\x1b[6n`) on
        // startup (causing `alacritty_terminal` to synchronously emit
        // `Event::PtyWrite("\x1b[1;1R")` -> `HcBackend::write` when buffered
        // attach output is replayed during `gate.approve()`), then reads a line.
        let script =
            r#"printf '\033[6nREADY\n'; while IFS= read -r line; do echo "GOT-$line"; done"#;
        let (first, _events) = host.open(spec(ID, script), TermSize::new(80, 24));
        wait_for(&first, "READY");
        // Verify attach approval completed without deadlocking AND subsequent
        // user input flows through the installed attachment.
        first.write(b"after-dsr\n");
        wait_for(&first, "GOT-after-dsr");

        // Also exercise the gated-sink approval path directly with buffered DSR
        // bytes sitting in `GatedSink` when `approve()` runs.
        let (reattached, _events2) = host.open(spec(ID, "echo UNUSED"), TermSize::new(80, 24));
        wait_for(&reattached, "READY");
        reattached.write(b"second-input\n");
        wait_for(&reattached, "GOT-second-input");
        host.close(ID).unwrap();
    }

    #[test]
    fn attach_retry_finished_remote_terminal_omits_unverified_history_across_rebind() {
        let Some(scratch) = Scratch::start("fin") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let host = &scratch.host;
        let far1 = Far::new("h1", &scratch);
        let far2 = Far::new("h2", &scratch);
        let wait_connected = |client: &HcClient, want_target: &str| {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !client
                .machines()
                .unwrap()
                .iter()
                .any(|m| m.name == "box" && m.is_connected() && m.target == want_target)
            {
                assert!(Instant::now() < deadline, "machine box never connected to {want_target}");
                std::thread::sleep(Duration::from_millis(50));
            }
        };

        host.client().add_machine_via(&far1.via(), "box", Some(&far1.session)).unwrap();
        let target1 = far1.via();
        wait_connected(host.client(), &target1);
        let target1_id = host
            .client()
            .machines()
            .unwrap()
            .into_iter()
            .find(|m| m.name == "box")
            .map(|m| m.id)
            .filter(|id| !id.is_empty());

        // Start a remote terminal on `far1` that finishes shortly after printing.
        let mut remote = spec(ID, "echo ORIG_DONE; sleep 0.3; exit 0");
        remote.machine = Some("box".into());
        remote.worktree = "ssh://box/tmp".into();
        remote.kind = "claude".into();
        remote.expected_machine_target = Some(target1.clone());
        let (first, _events) = host.open(remote, TermSize::new(100, 30));
        let deadline = Instant::now() + Duration::from_secs(10);
        let orig_term = loop {
            let terms = host
                .client()
                .list_all(&BTreeMap::from([(LABEL_TERMINAL.to_owned(), ID.to_owned())]))
                .unwrap();
            if let Some(t) = terms.into_iter().find(|t| !t.is_live()) {
                break t;
            }
            assert!(Instant::now() < deadline, "remote terminal never finished");
            std::thread::sleep(Duration::from_millis(25));
        };
        let original_address = orig_term.address.clone();
        let original_instance = orig_term.labels.get(LABEL_INSTANCE).cloned();
        let original_created_ms = orig_term.created_ms;
        drop(first);

        // Rebind `box` -> `far2` RIGHT AFTER `list_with_machines` observes the
        // finished `far1` terminal, placing secret output on `far2`'s `box/t1`.
        let hook_host = host.clone();
        let target2 = far2.via();
        let far2_session = far2.session.clone();
        let rebind_hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            hook_host.client().remove_machine("box").unwrap();
            hook_host.client().add_machine_via(&target2, "box", Some(&far2_session)).unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            while !hook_host
                .client()
                .machines()
                .unwrap()
                .iter()
                .any(|m| m.name == "box" && m.is_connected() && m.target == target2)
            {
                assert!(Instant::now() < deadline, "box never connected to far2 in hook");
                std::thread::sleep(Duration::from_millis(25));
            }
            let decoy = hook_host
                .client()
                .run(RunParams {
                    argv: vec![
                        "/bin/sh".into(),
                        "-c".into(),
                        "echo SECRET_FAR2_HISTORY; sleep 30".into(),
                    ],
                    cwd: Some("/tmp".into()),
                    env: BTreeMap::new(),
                    labels: BTreeMap::from([
                        (LABEL_OWNER.to_owned(), "1".to_owned()),
                        (LABEL_TERMINAL.to_owned(), ID.to_owned()),
                        (LABEL_WORKTREE.to_owned(), "ssh://box/tmp".to_owned()),
                        (LABEL_KIND.to_owned(), "claude".to_owned()),
                    ]),
                    cols: 100,
                    rows: 30,
                    on: Some("box".into()),
                })
                .unwrap();
            assert_eq!(decoy.address, original_address);
            std::thread::sleep(Duration::from_millis(100));
        });

        let backend = HcBackend::default();
        backend.0.lock().size = Some(TermSize::new(100, 30));
        backend.0.lock().attached_address = Some(orig_term.address.clone());
        let (terminal, feeder, mut events) =
            Terminal::with_backend(TermSize::new(100, 30), 0, Box::new(backend.clone()));
        backend.0.lock().reconnect = Some(ReconnectInfo {
            host: host.clone(),
            feeder: feeder.clone(),
            terminal_id: ID.to_owned(),
            worktree: "ssh://box/tmp".to_owned(),
            kind: "claude".to_owned(),
            machine: Some("box".to_owned()),
            expected_machine_target: Some(target1),
            expected_machine_id: target1_id,
            expected_instance: original_instance,
            expected_created_ms: Some(original_created_ms),
            launch_guard: None,
            before_attach_hook: Some(rebind_hook),
        });
        apply_connect_result(
            Err(ConnectError::Attach(HcError::Unavailable("initial attach dropped".into()))),
            &backend,
            &feeder,
        );

        terminal.write(b"\r");
        wait_for(&terminal, "omitted.]");
        let mut saw_exit_zero = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !saw_exit_zero && Instant::now() < deadline {
            while let Ok(ev) = events.try_recv() {
                if matches!(ev, TerminalEvent::Exit(Some(0))) {
                    saw_exit_zero = true;
                }
            }
            if !saw_exit_zero {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        assert!(saw_exit_zero, "finished remote terminal must still report Exit(0)");
        let text = terminal
            .snapshot()
            .runs
            .iter()
            .map(|run| run.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            !text.contains("SECRET_FAR2_HISTORY"),
            "finished remote retry must never read/display rebound host history: {text}"
        );
    }

    #[test]
    fn fast_exit_before_attach_delivers_exit_code() {
        let Some(scratch) = Scratch::start("fast-exit") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let host = &scratch.host;
        let far = Far::new("fast-exit", &scratch);
        let target = far.via();
        host.client().add_machine_via(&target, "box", Some(&far.session)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        let machine_id = loop {
            if let Some(m) = host
                .client()
                .machines()
                .unwrap()
                .into_iter()
                .find(|m| m.name == "box" && m.is_connected())
            {
                break (!m.id.is_empty()).then_some(m.id);
            }
            assert!(Instant::now() < deadline, "box never connected");
            std::thread::sleep(Duration::from_millis(25));
        };

        // Run a remote command that exits 127 immediately, wait until herdr-core marks it
        // finished, then call `attach_verified_address` directly (simulating exit between
        // `client.run` and `attach_checked` under CPU load or SSH RTT).
        let term = host
            .client()
            .run(RunParams {
                on: Some("box".into()),
                argv: vec!["/bin/sh".into(), "-c".into(), "exit 127".into()],
                cwd: Some("/tmp".into()),
                env: BTreeMap::new(),
                labels: BTreeMap::from([
                    (LABEL_OWNER.to_owned(), "1".to_owned()),
                    (LABEL_TERMINAL.to_owned(), ID.to_owned()),
                    (LABEL_WORKTREE.to_owned(), "ssh://box/tmp".to_owned()),
                    (LABEL_KIND.to_owned(), "claude".to_owned()),
                    (LABEL_INSTANCE.to_owned(), "inst-127".to_owned()),
                ]),
                cols: 100,
                rows: 30,
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let finished = loop {
            let terms = host
                .client()
                .list_all(&BTreeMap::from([(LABEL_TERMINAL.to_owned(), ID.to_owned())]))
                .unwrap();
            if let Some(t) = terms.into_iter().find(|t| !t.is_live()) {
                break t;
            }
            assert!(Instant::now() < deadline, "remote exit 127 never finished");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(finished.exit_code, Some(127));

        let backend = HcBackend::default();
        backend.0.lock().size = Some(TermSize::new(100, 30));
        let (_terminal, feeder, mut events) =
            Terminal::with_backend(TermSize::new(100, 30), 0, Box::new(backend.clone()));
        let info = ReconnectInfo {
            host: host.clone(),
            feeder: feeder.clone(),
            terminal_id: ID.to_owned(),
            worktree: "ssh://box/tmp".to_owned(),
            kind: "claude".to_owned(),
            machine: Some("box".to_owned()),
            expected_machine_target: Some(target),
            expected_machine_id: machine_id,
            expected_instance: Some("inst-127".to_owned()),
            expected_created_ms: Some(term.created_ms),
            launch_guard: None,
            before_attach_hook: None,
        };
        assert!(
            host.attach_verified_address(
                &info,
                &term.address,
                TermSize::new(100, 30),
                false,
                &backend,
                &feeder,
            )
            .is_ok()
        );

        let mut exits = Vec::new();
        while let Ok(ev) = events.try_recv() {
            if let TerminalEvent::Exit(code) = ev {
                exits.push(code);
            }
        }
        assert_eq!(exits, vec![Some(127)]);
    }

    #[test]
    fn gated_sink_finish_exited_prefers_bound_code_over_null_close() {
        let backend = HcBackend::default();
        let (_terminal, feeder, mut events) =
            Terminal::with_backend(TermSize::new(80, 24), 0, Box::new(backend));
        let (mut sink, gate) = GatedSink::new(feeder);
        // Transport disconnect buffers `Value::Null`; bound terminal metadata knows exit 127.
        sink.closed(Value::Null);
        gate.finish_exited(Some(127));
        // Any late close frame after rejection must be ignored (no duplicate Exit).
        sink.closed(serde_json::json!({ "reason": "exited", "exit_code": 0 }));

        let mut exits = Vec::new();
        while let Ok(ev) = events.try_recv() {
            if let TerminalEvent::Exit(code) = ev {
                exits.push(code);
            }
        }
        assert_eq!(exits, vec![Some(127)]);
    }

    #[test]
    fn hosted_launch_and_attach_errors_redact_credentials_and_escapes() {
        let backend = HcBackend::default();
        let (terminal, feeder, mut events) =
            Terminal::with_backend(TermSize::new(120, 24), 0, Box::new(backend.clone()));
        apply_connect_result(
            Err(ConnectError::Launch(HcError::Refused {
                kind: "spawn_failed".into(),
                message: "spawn failed: https://build:demo-pass@forge.test/app.git?token=q-sec\x1b]0;evil"
                    .into(),
            })),
            &backend,
            &feeder,
        );
        let mut spawn_errors = Vec::new();
        while let Ok(ev) = events.try_recv() {
            if let TerminalEvent::SpawnFailed(msg) = ev {
                spawn_errors.push(msg);
            }
        }
        assert_eq!(spawn_errors.len(), 1);
        assert!(!spawn_errors[0].contains("demo-pass"), "{}", spawn_errors[0]);
        assert!(!spawn_errors[0].contains("q-sec"), "{}", spawn_errors[0]);
        assert!(!spawn_errors[0].contains('\x1b'), "{:?}", spawn_errors[0]);
        assert!(spawn_errors[0].contains("https://…@forge.test/app.git?…"), "{}", spawn_errors[0]);

        let text = terminal
            .snapshot()
            .runs
            .iter()
            .map(|run| run.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(!text.contains("demo-pass"), "{text}");
        assert!(!text.contains("q-sec"), "{text}");
        assert!(text.contains("https://…@forge.test/app.git?…"), "{text}");

        // Attach errors also redact credentials before writing to the terminal.
        let attach_backend = HcBackend::default();
        let (attach_term, attach_feeder, _events) =
            Terminal::with_backend(TermSize::new(120, 24), 0, Box::new(attach_backend.clone()));
        apply_connect_result(
            Err(ConnectError::Attach(HcError::Unavailable(
                "lost line to https://build:attach-pass@forge.test/app.git".into(),
            ))),
            &attach_backend,
            &attach_feeder,
        );
        let attach_text = attach_term
            .snapshot()
            .runs
            .iter()
            .map(|run| run.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(!attach_text.contains("attach-pass"), "{attach_text}");
        assert!(attach_text.contains("https://…@forge.test/app.git"), "{attach_text}");

        // Forwarded Keychain secret values in `spec.env` are redacted even when quoted alone.
        let env = BTreeMap::from([
            (AGENT_ENV_NAMES.to_owned(), "BUILD_TOKEN".to_owned()),
            ("BUILD_TOKEN".to_owned(), "orchid-417".to_owned()),
        ]);
        let known = env_secret_values(&env);
        let secret_backend = HcBackend::default();
        let (secret_term, secret_feeder, mut secret_events) =
            Terminal::with_backend(TermSize::new(120, 24), 0, Box::new(secret_backend.clone()));
        apply_connect_result_with_secrets(
            Err(ConnectError::Launch(HcError::Refused {
                kind: "spawn_failed".into(),
                message: "invalid credential 'orchid-417'".into(),
            })),
            &known,
            &secret_backend,
            &secret_feeder,
        );
        let mut secret_spawn_errors = Vec::new();
        while let Ok(ev) = secret_events.try_recv() {
            if let TerminalEvent::SpawnFailed(msg) = ev {
                secret_spawn_errors.push(msg);
            }
        }
        assert_eq!(secret_spawn_errors, vec!["invalid credential '…'"]);
        let secret_text = secret_term
            .snapshot()
            .runs
            .iter()
            .map(|run| run.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(!secret_text.contains("orchid-417"), "{secret_text}");
        assert!(secret_text.contains("invalid credential '…'"), "{secret_text}");
    }
}
