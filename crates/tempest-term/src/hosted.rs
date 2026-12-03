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
    KIND as LABEL_KIND, OWNER as LABEL_OWNER, TERMINAL as LABEL_TERMINAL,
    WORKTREE as LABEL_WORKTREE,
};

/// Lines of history the core replays above the screen on attach.
const ATTACH_HISTORY: u32 = 5_000;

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
    /// requires the connected machine's `target` to still equal this exact
    /// string right before calling `client.run`, aborting if the SSH alias was
    /// reassigned while waiting or reconnecting.
    pub expected_machine_target: Option<String>,
    /// Optional `(generation_counter, expected_generation)` checked both while
    /// waiting for a machine and right before calling `client.run`, so revoking
    /// Keychain consent or changing host state after `open` aborts a
    /// credential-bearing launch before it can dispatch.
    pub launch_guard: Option<(Arc<std::sync::atomic::AtomicU64>, u64)>,
}

#[derive(Default)]
struct Link {
    attachment: Option<Attachment>,
    /// Typed before the stream was open.
    queued: Vec<u8>,
    size: Option<TermSize>,
    released: bool,
}

/// A terminal's connection to the core. Input typed before the attach
/// completes is held and sent once it does.
#[derive(Clone, Default)]
struct HcBackend(Arc<Mutex<Link>>);

impl Backend for HcBackend {
    fn write(&self, bytes: &[u8]) {
        let mut link = self.0.lock();
        match &link.attachment {
            Some(attachment) => attachment.write(bytes),
            None => link.queued.extend_from_slice(bytes),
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
    }
}

struct Sink(Feeder);

impl AttachSink for Sink {
    fn data(&mut self, bytes: &[u8]) {
        self.0.feed(bytes);
    }

    fn closed(&mut self, reason: Value) {
        match reason.get("reason").and_then(Value::as_str) {
            Some(_) => {
                let code = reason.get("exit_code").and_then(Value::as_u64).map(|code| code as u32);
                self.0.exited(code);
            }
            // The connection dropped; the program may well still be running.
            None => self.0.feed(b"\r\n\x1b[33m[Lost the connection to herdr-core.]\x1b[0m\r\n"),
        }
    }
}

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
        let host = self.clone();
        let spawned = std::thread::Builder::new().name("hc-open".into()).spawn({
            let feeder = feeder.clone();
            move || {
                if let Err(error) = host.connect_terminal(&spec, size, &backend, &feeder) {
                    feeder.feed(format!("\x1b[31m{error}\x1b[0m\r\n").as_bytes());
                    feeder.exited(None);
                }
            }
        });
        if spawned.is_err() {
            feeder.feed(b"\x1b[31mCould not start a thread for this terminal.\x1b[0m\r\n");
            feeder.exited(None);
        }
        (terminal, events)
    }

    fn connect_terminal(
        &self,
        spec: &OpenSpec,
        size: TermSize,
        backend: &HcBackend,
        feeder: &Feeder,
    ) -> Result<(), HcError> {
        // Held from the look for the terminal until it has been started,
        // and not while waiting for a machine: a view waiting behind
        // another waits only for one look and one start.
        let lock = start_lock(&spec.terminal_id);
        let (existing, starting) = match &spec.machine {
            None => {
                let starting = lock.lock();
                (
                    self.find(&spec.terminal_id, None, Some(&spec.worktree), Some(&spec.kind))?,
                    starting,
                )
            }
            Some(machine) => loop {
                // Until the machine answers, nothing is known about what
                // runs there: starting the program now could start it twice.
                if !self.await_machine(
                    machine,
                    spec.expected_machine_target.as_deref(),
                    spec.launch_guard.as_ref(),
                    backend,
                    feeder,
                )? {
                    return Ok(());
                }
                let starting = lock.lock();
                // And the answer that says the terminal is not there must
                // itself show the machine connected: one that dropped, or
                // was slow, between the two questions is left out of it.
                let labels =
                    BTreeMap::from([(LABEL_TERMINAL.to_owned(), spec.terminal_id.clone())]);
                let (mut found, machines) = self.client.list_with_machines(&labels)?;
                if let Some(known) =
                    machines.iter().find(|known| known.name == *machine && known.is_connected())
                {
                    if let Some(want_target) = spec.expected_machine_target.as_deref()
                        && known.target != want_target
                    {
                        return Err(HcError::Refused {
                            kind: "target_changed".to_owned(),
                            message: format!(
                                "SSH target for {machine} changed before launch; aborted."
                            ),
                        });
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
                    break (found.into_iter().next(), starting);
                }
                drop(starting);
            },
        };
        let terminal = match existing {
            Some(terminal) => terminal,
            None => {
                if spec.attach_only {
                    return Err(HcError::Refused {
                        kind: "not_found".to_owned(),
                        message: "terminal ended before it could be attached".to_owned(),
                    });
                }
                if let Some((counter, expected)) = &spec.launch_guard
                    && counter.load(std::sync::atomic::Ordering::SeqCst) != *expected
                {
                    return Err(HcError::Refused {
                        kind: "launch_invalidated".to_owned(),
                        message: "launch cancelled because host settings or credentials changed"
                            .to_owned(),
                    });
                }
                // The tab was hidden or closed while this was under way:
                // nothing is started for a view that is gone.
                if backend.0.lock().released {
                    return Ok(());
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
                self.client.run(RunParams {
                    argv: spec.command.clone(),
                    cwd: spec.cwd.clone(),
                    env: spec.env.clone(),
                    labels,
                    cols: size.cols,
                    rows: size.rows,
                    on: spec.machine.clone(),
                })?
            }
        };
        drop(starting);
        if !terminal.is_live() {
            // It ended while nobody was looking. Show what it left on screen.
            let last = self.client.read(&terminal.address, ATTACH_HISTORY)?;
            feeder.feed(last.trim_end().replace('\n', "\r\n").as_bytes());
            feeder.exited(terminal.exit_code.map(|code| code as u32));
            return Ok(());
        }
        // The view may have been resized while this was under way.
        let size = backend.0.lock().size.unwrap_or(size);
        let sink = Box::new(Sink(feeder.clone()));
        let attachment =
            self.client.attach(&terminal.address, size.cols, size.rows, ATTACH_HISTORY, sink)?;

        let mut link = backend.0.lock();
        if link.released {
            // The tab was hidden or closed meanwhile.
            return Ok(());
        }
        if let Some(latest) = link.size.filter(|latest| *latest != size) {
            attachment.resize(latest.cols, latest.rows);
        }
        let queued = std::mem::take(&mut link.queued);
        if !queued.is_empty() {
            attachment.write(&queued);
        }
        link.attachment = Some(attachment);
        Ok(())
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
    fn end(&self, terminal: &HcTerminal) -> Result<(), HcError> {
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
        _state: tempfile::TempDir,
    }

    impl Scratch {
        fn start(name: &str) -> Option<Scratch> {
            let hc = find_hc(&std::env::var("PATH").unwrap_or_default())?;
            let state = tempfile::Builder::new().prefix("hc").tempdir_in("/tmp").unwrap();
            let session = format!("tt-{name}-{}", std::process::id());
            let socket =
                state.path().join("herdr-core").join(&session).join(format!("{session}.sock"));
            let started = std::process::Command::new(&hc)
                .args(["server", "start"])
                .env("HC_SESSION", &session)
                .env("XDG_STATE_HOME", state.path())
                .env_remove("XDG_RUNTIME_DIR")
                .env_remove("HC_SOCKET")
                .output()
                .unwrap();
            assert!(started.status.success());
            let deadline = Instant::now() + Duration::from_secs(10);
            let client = loop {
                match HcClient::connect_socket(&socket) {
                    Ok(client) => break client,
                    Err(error) => assert!(Instant::now() < deadline, "{error}"),
                }
                std::thread::sleep(Duration::from_millis(50));
            };
            Some(Scratch { host: SessionHost::from_client(client), _state: state })
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = self.host.client().stop_server();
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
            expected_machine_target: None,
            launch_guard: None,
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
        state: tempfile::TempDir,
        session: String,
    }

    impl Far {
        fn new(name: &str) -> Far {
            let state = tempfile::Builder::new().prefix("hf").tempdir_in("/tmp").unwrap();
            let far = Far { state, session: format!("tt-far-{name}-{}", std::process::id()) };
            let dir = far.state.path().display();
            std::fs::write(
                far.state.path().join("link.sh"),
                format!(
                    "[ -e {dir}/down ] && exit 1\necho $$ > {dir}/link.pid\nunset XDG_RUNTIME_DIR HC_SOCKET HC_SESSION\n\
                     XDG_STATE_HOME={dir} exec sh -c \"$1\"\n"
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

    impl Drop for Far {
        fn drop(&mut self) {
            let session = &self.session;
            let socket =
                self.state.path().join("herdr-core").join(session).join(format!("{session}.sock"));
            if let Ok(client) = HcClient::connect_socket(&socket) {
                let _ = client.stop_server();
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
        let far = Far::new("wait");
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
        let script = "trap 'stty size' WINCH; echo ready; read line; exit 3";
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
        let far = Far::new("guard");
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
}
