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

/// Marks a terminal as one of Tempest's.
pub const LABEL_OWNER: &str = "tempest";
/// The terminal id a tab refers to it by.
pub const LABEL_TERMINAL: &str = "tempest.terminal";
pub const LABEL_WORKSPACE: &str = "tempest.workspace";
pub const LABEL_KIND: &str = "tempest.kind";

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
    pub workspace: String,
    /// The tab kind: shell, claude, and so on.
    pub kind: String,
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

    /// Tempest's live terminals, by the terminal id their tab uses.
    pub fn hosted(&self) -> Result<BTreeMap<String, HcTerminal>, HcError> {
        Ok(self
            .client
            .list(&Self::ours())?
            .into_iter()
            .filter_map(|terminal| Some((terminal.labels.get(LABEL_TERMINAL)?.clone(), terminal)))
            .collect())
    }

    fn find(&self, terminal_id: &str) -> Result<Option<HcTerminal>, HcError> {
        let labels = BTreeMap::from([(LABEL_TERMINAL.to_owned(), terminal_id.to_owned())]);
        Ok(self.client.list(&labels)?.into_iter().next())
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
        let existing = self.find(&spec.terminal_id)?;
        let terminal = match existing {
            Some(terminal) => terminal,
            None => {
                let mut labels = Self::ours();
                labels.insert(LABEL_TERMINAL.to_owned(), spec.terminal_id.clone());
                labels.insert(LABEL_WORKSPACE.to_owned(), spec.workspace.clone());
                labels.insert(LABEL_KIND.to_owned(), spec.kind.clone());
                self.client.run(RunParams {
                    argv: spec.command.clone(),
                    cwd: spec.cwd.clone(),
                    env: spec.env.clone(),
                    labels,
                    cols: size.cols,
                    rows: size.rows,
                })?
            }
        };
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

    /// End a tab's program, if it is still running.
    pub fn close(&self, terminal_id: &str) -> Result<(), HcError> {
        match self.find(terminal_id)? {
            Some(terminal) => self.client.kill(&terminal.address),
            None => Ok(()),
        }
    }

    /// End every terminal of Tempest's. Returns how many there were.
    pub fn close_all(&self) -> Result<usize, HcError> {
        let hosted = self.hosted()?;
        for terminal in hosted.values() {
            self.client.kill(&terminal.address)?;
        }
        Ok(hosted.len())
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
            workspace: "/ws/a".into(),
            kind: "shell".into(),
        }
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
        assert_eq!(hosted[ID].labels[LABEL_WORKSPACE], "/ws/a");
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
}
