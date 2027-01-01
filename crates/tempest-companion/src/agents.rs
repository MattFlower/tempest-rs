//! Reading an agent and answering it (docs/companion-api.md, "Reading and
//! answering an agent").
//!
//! Everything here asks herdr-core itself and blocks, so the server calls
//! it on a blocking thread. Nothing is taken from the hub's lists that
//! decides whether something may be typed. No screen, message or key is
//! ever logged.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use parking_lot::Mutex;
use serde_json::Value;
use tempest_control::service::{Caller, Control, Withdrawal};
use tempest_control::text::sanitize_message;
use tempest_control::types::{AgentKind, ControlError, SendMessageParams};
use tempest_core::companion::Files;
use tempest_core::config::Paths;
use tempest_hc::{HcClient, HcError, HcTerminal, labels};
use tokio::sync::watch;

use crate::api::{AgentHistory, AgentScreen, AgentStatus, Key, SeenReply};
use crate::colors::{self, TRIES};
use crate::hub::{CoreAddress, Hub};
use crate::program::is_the_agent;
use crate::screen::{Fingerprint, exact, in_shell_mode, looks_like_a_prompt};
use crate::server::Failure;

/// The most of a screen, and of a history, that is sent.
const MAX_SCREEN: usize = 64 * 1024;
const MAX_HISTORY: usize = 256 * 1024;
/// The most of the colours of each, as JSON.
const MAX_SCREEN_COLORS: usize = 64 * 1024;
const MAX_HISTORY_COLORS: usize = 256 * 1024;
/// Lines of history: asked for, and at most.
pub const HISTORY_LINES: usize = 300;
const MAX_LINES: usize = 1000;
const SCREEN_TIMEOUT: Duration = Duration::from_secs(20);
/// Reading history may mean scrolling through a program's own.
const HISTORY_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a key waits for a person to stop typing on the Mac.
const QUIET_TIMEOUT: Duration = Duration::from_secs(30);
const KEY_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a program is given to draw what a key did.
const REDRAW: Duration = Duration::from_millis(300);
/// How often a message that waits is looked after.
const LOOK_AGAIN: Duration = Duration::from_millis(100);
/// How long another machine has to take a message back before the connection
/// is given up. It then does so by itself, for want of a word from here.
const TAKES_BACK_WITHIN: Duration = Duration::from_secs(5);
/// How long an agent has to stop after each Esc.
const STOPS_WITHIN: Duration = Duration::from_millis(1500);

pub struct Agents {
    hub: Arc<Hub>,
    core: CoreAddress,
    paths: Paths,
    /// The connection these requests share, made when first needed.
    client: Mutex<Option<HcClient>>,
    /// How often phones have typed into each agent.
    typed: Mutex<HashMap<String, u64>>,
    /// Held while a key is checked and pressed, one lock an agent.
    pressing: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Where Settings → Phone keeps "Allow typing into shells".
    files: Files,
    /// When a stream last typed into each terminal, and whether it stopped
    /// part-way through an escape sequence.
    pub(crate) streamed: Mutex<HashMap<String, Streamed>>,
}

/// What a stream last typed into a terminal, and what it may have left in
/// the agent's prompt (`typing.rs`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Streamed {
    pub(crate) at: Instant,
    /// When the terminal it was typed into was made.
    pub(crate) created_ms: u64,
    /// It stopped part-way through an escape sequence.
    pub(crate) unfinished: bool,
    /// How much was typed since a line was last submitted: bytes, and
    /// much more for each key that could move the cursor or add a line.
    pub(crate) weight: usize,
    /// A `!` was among it.
    pub(crate) bang: bool,
    /// The last byte was a backslash, which makes an Enter a new line.
    pub(crate) backslash: bool,
}

pub(crate) fn failure(
    status: StatusCode,
    kind: &'static str,
    message: impl Into<String>,
) -> Failure {
    Failure(status, kind, message.into())
}

pub(crate) fn not_running() -> Failure {
    failure(StatusCode::CONFLICT, "agent_not_running", "This agent is not running")
}

pub(crate) fn shell_input_off(message: &str) -> Failure {
    failure(StatusCode::FORBIDDEN, "shell_input_off", message)
}

fn needs_input() -> Failure {
    failure(
        StatusCode::CONFLICT,
        "agent_needs_input",
        "This agent is waiting at a prompt, so the message was not typed",
    )
}

/// The core at `socket` would type a message after it was withdrawn.
fn core_too_old(socket: &Path) -> Failure {
    too_old_to_send("", &update_command(socket))
}

/// The core on `machine` would. The core at `socket`, which reaches it, copies
/// its own `hc` there, so that one must be new enough first.
fn host_core_too_old(socket: &Path, itself_too_old: bool, machine: &str) -> Failure {
    let session = session_of(socket);
    let first =
        if itself_too_old { format!("{} && ", update_command(socket)) } else { String::new() };
    too_old_to_send(
        &format!(" on {machine}"),
        &format!("{first}HC_SESSION={session} hc machine update {machine}"),
    )
}

fn too_old_to_send(on: &str, command: &str) -> Failure {
    failure(
        StatusCode::CONFLICT,
        "herdr_core_too_old",
        format!(
            "Sending messages needs herdr-core 0.1.20 or later{on}, so nothing was typed. \
             Run `{command}` on the Mac"
        ),
    )
}

/// Names the core's session: a plain `hc update` restarts only the core of
/// `hc`'s own default session, and leaves this one as old as it was.
fn update_command(socket: &Path) -> String {
    format!("HC_SESSION={} hc update", session_of(socket))
}

fn session_of(socket: &Path) -> std::borrow::Cow<'_, str> {
    socket.file_stem().unwrap_or_default().to_string_lossy()
}

pub(crate) fn delivery_unknown(message: &str) -> Failure {
    failure(StatusCode::CONFLICT, "delivery_unknown", message)
}

pub(crate) fn core_unavailable() -> Failure {
    failure(
        StatusCode::SERVICE_UNAVAILABLE,
        "herdr_core_unavailable",
        "herdr-core is not running or did not answer",
    )
}

fn host_unreachable() -> Failure {
    failure(
        StatusCode::SERVICE_UNAVAILABLE,
        "host_unreachable",
        "The machine this agent runs on cannot be reached",
    )
}

/// What an error of herdr-core's about terminal `address` means, when
/// nothing can have been typed.
pub(crate) fn core_failure(error: HcError, address: &str) -> Failure {
    match error.kind() {
        Some("not_found" | "finished") => not_running(),
        Some(_) if address.contains('/') => host_unreachable(),
        Some(kind) => {
            failure(StatusCode::INTERNAL_SERVER_ERROR, "internal", format!("herdr-core: {kind}"))
        }
        None => core_unavailable(),
    }
}

/// What an error from pressing a key means: unless herdr-core says the
/// key went nowhere, it may have been pressed.
fn pressed_failure(error: HcError) -> Failure {
    match error.kind() {
        Some("not_found" | "finished") => not_running(),
        _ => delivery_unknown("The key may or may not have been pressed"),
    }
}

/// What a refusal of `Control::send`'s means.
fn control_failure(error: ControlError) -> Failure {
    match error.code.as_str() {
        "agent_needs_input" => needs_input(),
        "agent_not_running" | "agent_not_found" | "finished" | "not_found" => not_running(),
        "not_an_agent" => shell_input_off("This terminal is not an agent's"),
        "target_changed" | "ambiguous_agent_id" => changed(),
        "multiline_unsafe" => failure(
            StatusCode::CONFLICT,
            "multiline_unsafe",
            "This agent cannot be sent more than one line safely just now",
        ),
        "invalid_request" | "bad_request" => {
            failure(StatusCode::BAD_REQUEST, "bad_request", "The message cannot be sent")
        }
        _ => delivery_unknown("The message may or may not have been delivered"),
    }
}

pub(crate) fn changed() -> Failure {
    failure(StatusCode::CONFLICT, "agent_changed", "Another terminal has this agent's place now")
}

/// The end of `text`, whole lines, within `most` bytes; and how many lines
/// were cut off above it.
fn end_of(text: &str, most: usize) -> (String, usize) {
    let text: Vec<&str> = text.trim_end().lines().map(str::trim_end).collect();
    let mut from = text.len();
    let mut size = 0;
    while from > 0 && size + text[from - 1].len() < most {
        from -= 1;
        size += text[from].len() + 1;
    }
    (text[from..].join("\n"), from)
}

/// Whether the session that asked for something has been cut off since.
pub(crate) fn cut_off(ended: &watch::Receiver<()>) -> bool {
    ended.has_changed().is_err()
}

impl Agents {
    pub fn new(hub: Arc<Hub>, core: CoreAddress, paths: Paths) -> Arc<Agents> {
        Arc::new(Agents {
            hub,
            core,
            client: Mutex::default(),
            typed: Mutex::default(),
            pressing: Mutex::default(),
            files: Files::of(&paths),
            streamed: Mutex::default(),
            paths,
        })
    }

    /// A phone has this terminal in front of its user.
    pub(crate) fn looked_at(&self, id: &str, lasting: Duration) {
        self.hub.looked_at(id, lasting);
    }

    /// Whether the Mac's user has turned on "Allow typing into shells", as
    /// `settings.json` says this moment. It is read every time something
    /// is to be typed, so that turning it off holds at once.
    pub fn shell_input(&self) -> bool {
        self.files.read_settings().shell_input
    }

    pub(crate) fn client(&self) -> Result<HcClient, Failure> {
        let mut client = self.client.lock();
        if let Some(client) = client.as_ref().filter(|client| client.is_connected()) {
            return Ok(client.clone());
        }
        let fresh = self.connect()?;
        *client = Some(fresh.clone());
        Ok(fresh)
    }

    pub(crate) fn connect(&self) -> Result<HcClient, Failure> {
        HcClient::connect_socket(&self.core.socket).map_err(|_| core_unavailable())
    }

    /// The terminal of agent `id`, as herdr-core has it now.
    fn find(&self, client: &HcClient, id: &str) -> Result<(HcTerminal, AgentKind), Failure> {
        let (terminal, kind) = self.find_any(client, id)?;
        match kind {
            Some(kind) => Ok((terminal, kind)),
            None => Err(failure(
                StatusCode::FORBIDDEN,
                "not_an_agent",
                "This terminal does not run an agent",
            )),
        }
    }

    /// The terminal with `id`, an agent's or not, as herdr-core has it now;
    /// and which agent it is labelled as, if any.
    pub(crate) fn find_any(
        &self,
        client: &HcClient,
        id: &str,
    ) -> Result<(HcTerminal, Option<AgentKind>), Failure> {
        let wanted = BTreeMap::from([
            (labels::OWNER.to_owned(), "1".to_owned()),
            (labels::TERMINAL.to_owned(), id.to_owned()),
        ]);
        let mut found = client.list_all(&wanted).map_err(|error| core_failure(error, ""))?;
        // A terminal on another machine belongs to a folder on that
        // machine or to nothing, as in the lists.
        found.retain(|terminal| match terminal.address.split_once('/') {
            Some((machine, _)) => {
                let of = terminal.labels.get(labels::WORKTREE).map(String::as_str);
                of.and_then(tempest_core::hosts::parse_host_path)
                    .is_some_and(|(host, _)| host == machine)
            }
            None => true,
        });
        // Nor may one there take the place of one here, running or ended.
        if found.iter().any(|terminal| !terminal.address.contains('/')) {
            found.retain(|terminal| !terminal.address.contains('/'));
        }
        // Which of two running ones is meant cannot be known.
        if found.iter().filter(|terminal| terminal.is_live()).count() > 1 {
            return Err(changed());
        }
        let Some(terminal) =
            found.into_iter().max_by_key(|terminal| (terminal.is_live(), terminal.created_ms))
        else {
            // An agent's or a shell's: a machine out of reach lists none.
            let remote = self.hub.agent(id).is_some_and(|agent| agent.host.is_some())
                || self.hub.terminals().iter().any(|shell| shell.id == id && shell.host.is_some());
            return Err(if remote {
                host_unreachable()
            } else {
                failure(StatusCode::NOT_FOUND, "agent_not_found", "There is no such agent")
            });
        };
        let kind = terminal.labels.get(labels::KIND).and_then(|kind| AgentKind::parse(kind));
        Ok((terminal, kind))
    }

    /// The terminal of agent `id`, if a phone may type into it now.
    fn find_to_type(
        &self,
        client: &HcClient,
        id: &str,
    ) -> Result<(HcTerminal, AgentKind), Failure> {
        // With typing into shells allowed, what is refused here is only
        // that these requests are an agent's: a shell is typed into on its
        // stream.
        let shells = self.shell_input();
        let (terminal, kind) = self.find(client, id).map_err(|failure| match failure.1 {
            "not_an_agent" if !shells => shell_input_off("This terminal is not an agent's"),
            _ => failure,
        })?;
        may_type(&terminal, kind, shells)?;
        Ok((terminal, kind))
    }

    fn typed(&self, id: &str) -> u64 {
        self.typed.lock().get(id).copied().unwrap_or(0)
    }

    /// Phones have typed into `id`: no screen read before this is current.
    pub(crate) fn note_typing(&self, id: &str) {
        *self.typed.lock().entry(id.to_owned()).or_default() += 1;
    }

    fn fingerprint(
        &self,
        typed: u64,
        terminal: &HcTerminal,
        kind: AgentKind,
        text: &str,
    ) -> Fingerprint {
        Fingerprint::of(self.hub.epoch(), typed, terminal, kind.as_str(), text)
    }

    // --- Reading ---

    pub fn screen(&self, id: &str, since: Option<&str>) -> Result<AgentScreen, Failure> {
        let client = self.client()?;
        let mut tries = TRIES;
        let (known, typed, terminal, kind, read) = loop {
            // The turn, and what counts as the same screen, from before the
            // screen is read: what changes in between then counts as unseen.
            let known = self.hub.agent(id);
            let typed = self.typed(id);
            let (terminal, kind) = self.find(&client, id)?;
            let read = colors::read(&client, &terminal, 0, SCREEN_TIMEOUT)
                .map_err(|error| core_failure(error, &terminal.address))?;
            tries -= 1;
            // All of it afresh, so that the colours are never of another text.
            if !read.changed || tries == 0 {
                break (known, typed, terminal, kind, read);
            }
        };
        // Whatever is told from the screen is told from its text alone. A
        // change of colour is no other screen to press a key on.
        let text = read.text();
        let screen = self.fingerprint(typed, &terminal, kind, text).token();
        let shells = self.shell_input();
        let refused = may_type(&terminal, kind, shells)
            .and_then(|()| if shells { Ok(()) } else { not_in_shell_mode(text) })
            .err()
            .map(|Failure(_, kind, _)| kind.to_owned());
        let (text, cut) = end_of(text, MAX_SCREEN);
        let colors =
            read.looks.and_then(|looks| colors::colors(&looks, cut, &text, MAX_SCREEN_COLORS));
        let (status, needs, turn) = match known {
            Some(agent) => (agent.status, agent.needs, agent.turn.unwrap_or(0)),
            // Launched this moment: the hub has yet to hear of it.
            None if terminal.is_live() => (AgentStatus::Idle, None, terminal.turn),
            None => (AgentStatus::Exited, None, terminal.turn),
        };
        let version = exact(&[
            &text,
            &serde_json::to_string(&colors).unwrap_or_default(),
            &screen,
            &format!("{status:?} {needs:?} {turn} {refused:?} {}", terminal.cols),
        ]);
        let unchanged = since == Some(version.as_str());
        Ok(AgentScreen {
            agent_id: id.to_owned(),
            epoch: self.hub.epoch().to_owned(),
            screen,
            version,
            unchanged,
            text: (!unchanged).then_some(text),
            colors: colors.filter(|_| !unchanged),
            truncated: cut > 0,
            columns: terminal.cols,
            rows: terminal.rows,
            status,
            needs,
            turn,
            input_refused: refused,
        })
    }

    pub fn history(&self, id: &str, lines: usize) -> Result<AgentHistory, Failure> {
        let client = self.client()?;
        let (terminal, kind) = self.find(&client, id)?;
        // Reading back may scroll the program, which only an agent, or a
        // program that has ended, may be asked to do.
        let scrolls = !terminal.is_live() || is_the_agent(&terminal, kind);
        let lines = if scrolls { lines.min(MAX_LINES) } else { 0 };
        let lock = self.pressing_lock(id);
        let _pressing = lock.lock();
        let mut tries = TRIES;
        let read = loop {
            let read = colors::read(&client, &terminal, lines, HISTORY_TIMEOUT)
                .map_err(|error| core_failure(error, &terminal.address))?;
            tries -= 1;
            if !read.changed || tries == 0 {
                break read;
            }
        };
        let (text, cut) = end_of(read.text(), MAX_HISTORY);
        let answer = &read.answer;
        let complete = answer["complete"].as_bool().unwrap_or(true);
        Ok(AgentHistory {
            agent_id: id.to_owned(),
            colors: read
                .looks
                .and_then(|looks| colors::colors(&looks, cut, &text, MAX_HISTORY_COLORS)),
            text,
            truncated: cut > 0,
            complete: complete && scrolls && answer["why"] == Value::Null,
        })
    }

    // --- Answering ---

    pub(crate) fn pressing_lock(&self, id: &str) -> Arc<Mutex<()>> {
        let mut pressing = self.pressing.lock();
        // Agents come and go; a lock nobody holds is not worth keeping.
        if pressing.len() > 256 {
            pressing.retain(|_, lock| Arc::strong_count(lock) > 1);
        }
        pressing.entry(id.to_owned()).or_default().clone()
    }

    /// Press `key`, if the agent's screen is still `shown`.
    pub fn key(
        &self,
        id: &str,
        key: Key,
        shown: &str,
        ended: &watch::Receiver<()>,
    ) -> Result<(), Failure> {
        let client = self.client()?;
        let (terminal, _) = self.find_to_type(&client, id)?;
        // One at a time, so that the second of two taps is checked against
        // what the first did.
        let lock = self.pressing_lock(id);
        let _pressing = lock.lock();
        // Wait, typing nothing, until nobody is typing on the Mac: whoever
        // is may be answering this very prompt.
        client.keys(&terminal.address, &[], QUIET_TIMEOUT).map_err(|error| match error {
            HcError::Timeout(_) => failure(
                StatusCode::SERVICE_UNAVAILABLE,
                "too_busy",
                "Somebody is typing into this agent on the Mac",
            ),
            error => core_failure(error, &terminal.address),
        })?;
        // Everything is looked at here, right before the key.
        let typed = self.typed(id);
        let (terminal, kind) = self.find_to_type(&client, id)?;
        let text = client
            .read(&terminal.address, 0)
            .map_err(|error| core_failure(error, &terminal.address))?;
        if !self.fingerprint(typed, &terminal, kind, &text).still_is(shown) {
            return Err(failure(
                StatusCode::CONFLICT,
                "screen_changed",
                "The agent's screen has changed since it was read; the key was not pressed",
            ));
        }
        // These can only leave that mode; another might run what is typed.
        if !matches!(key, Key::Esc | Key::CtrlC | Key::Backspace) && !self.shell_input() {
            not_in_shell_mode(&text)?;
        }
        if cut_off(ended) {
            return Err(session_over());
        }
        self.note_typing(id);
        client.keys(&terminal.address, &[key.name()], KEY_TIMEOUT).map_err(pressed_failure)?;
        std::thread::sleep(REDRAW);
        Ok(())
    }

    /// Press Esc until the agent stops. Says whether it did, if it reports
    /// what it is doing.
    pub fn interrupt(
        &self,
        id: &str,
        ended: &watch::Receiver<()>,
    ) -> Result<Option<bool>, Failure> {
        let client = self.client()?;
        let busy = |terminal: &HcTerminal| {
            terminal.reported_state().map(|state| matches!(state, "working" | "blocked"))
        };
        for press in 0..2 {
            let (terminal, _) = self.find_to_type(&client, id)?;
            match busy(&terminal) {
                Some(false) => return Ok(Some(true)),
                // Not known to have gone on working: once is enough.
                None if press > 0 => return Ok(None),
                _ => {}
            }
            if cut_off(ended) {
                return Err(session_over());
            }
            self.note_typing(id);
            client
                .keys(&terminal.address, &[Key::Esc.name()], KEY_TIMEOUT)
                .map_err(pressed_failure)?;
            let until = Instant::now() + STOPS_WITHIN;
            while Instant::now() < until {
                std::thread::sleep(Duration::from_millis(100));
                let terminal = client.get(&terminal.address).map_err(pressed_failure)?;
                match busy(&terminal) {
                    Some(false) => return Ok(Some(true)),
                    None => return Ok(None),
                    Some(true) => {}
                }
            }
        }
        Ok(Some(false))
    }

    /// Type a message of the user's and press Enter.
    pub fn send(&self, id: &str, text: &str, ended: &watch::Receiver<()>) -> Result<(), Failure> {
        let message = sanitize_message(text);
        if message.trim().is_empty() {
            return Err(failure(
                StatusCode::BAD_REQUEST,
                "bad_request",
                "There is nothing in the message to type",
            ));
        }
        // Asked once: what was allowed when it was asked is what is typed.
        let shells = self.shell_input();
        if runs_in_a_shell(&message) && !shells {
            return Err(shell_input_off(
                "A message with a line starting with ! could be run as a shell command",
            ));
        }
        // A connection of its own, which can be hung up on.
        let client = self.connect()?;
        let watcher = self.client()?;
        let machine = self.machine_of(&watcher, id)?;
        let (terminal, kind) = self.find_to_type(&watcher, id)?;
        let address = terminal.address.clone();
        let screen = {
            // In turn with what a stream types, and not before the agent
            // has drawn it: a `!` typed there a moment ago must be seen.
            let lock = self.pressing_lock(id);
            let _typing = lock.lock();
            if !shells {
                self.wait_for_what_was_streamed(id);
            }
            watcher.read(&address, 0).map_err(|error| core_failure(error, &address))?
        };
        if !shells {
            not_in_shell_mode(&screen)?;
        }
        // Whether only the switch lets this message be typed.
        let needs_shells = shells && (runs_in_a_shell(&message) || in_shell_mode(&screen));
        if terminal.reported_state() == Some("blocked") || looks_like_a_prompt(&screen) {
            return Err(needs_input());
        }
        // It may have to wait for a draft, which cannot be told from here,
        // and an older core types it even after it is withdrawn. (On another
        // machine that machine's core does the waiting, and is asked there.)
        let host = address.split_once('/').map(|(machine, _)| machine);
        if host.is_none() && !client.withdraws_on_hang_up() {
            return Err(core_too_old(&self.core.socket));
        }
        if cut_off(ended) {
            return Err(session_over());
        }
        let label = |key: &str| terminal.labels.get(key).cloned();
        let params = SendMessageParams {
            target_id: id.to_owned(),
            message,
            // To this very terminal, or to none.
            expected_address: Some(address.clone()),
            expected_worktree: label(labels::WORKTREE),
            expected_kind: label(labels::KIND),
            expected_instance: label(labels::INSTANCE),
            expected_created_ms: Some(terminal.created_ms),
            expected_machine_id: machine,
            ..Default::default()
        };
        // Nobody in particular: the user, not an agent.
        let caller = Caller { cwd: "/".into(), ..Caller::default() };
        let mut control = Control::new(client.clone(), self.paths.clone(), caller);
        let withdrawal = Withdrawal::default();
        control.withdrawal = Some(withdrawal.clone());
        self.note_typing(id);
        let done = AtomicBool::new(false);
        let withdrawn = AtomicBool::new(false);
        let sent = std::thread::scope(|scope| {
            // It may wait a minute for a draft on the Mac. Until it is
            // typed, it must still be an agent that it would be typed into.
            let guard = scope.spawn(|| {
                while !done.load(Ordering::Acquire) {
                    std::thread::park_timeout(LOOK_AGAIN);
                    if done.load(Ordering::Acquire) {
                        return;
                    }
                    // Allowed into shells when it was asked, perhaps not now.
                    if cut_off(ended)
                        || (!(shells && self.shell_input())
                            && (needs_shells || became_a_shell(&watcher, &address, kind)))
                    {
                        withdrawn.store(true, Ordering::Release);
                        if host.is_some() {
                            // Not heard of there if this hung up at once.
                            withdrawal.withdraw();
                            let until = Instant::now() + TAKES_BACK_WITHIN;
                            while !done.load(Ordering::Acquire) && Instant::now() < until {
                                std::thread::park_timeout(LOOK_AGAIN);
                            }
                        }
                        client.hang_up();
                        return;
                    }
                }
            });
            let sent = control.send(params);
            done.store(true, Ordering::Release);
            guard.thread().unpark();
            sent
        });
        match sent {
            Ok(_) => Ok(()),
            Err(error) if error.code == "herdr_core_too_old" => Err(host_core_too_old(
                &self.core.socket,
                !client.withdraws_on_hang_up(),
                host.unwrap_or_default(),
            )),
            // The waiting is done on the host, which did not say that it
            // heard of it.
            Err(error)
                if withdrawn.load(Ordering::Acquire)
                    && host.is_some()
                    && error.code != "withdrawn" =>
            {
                Err(delivery_unknown(
                    "The message stopped being allowed while it waited to be typed. The \
                     agent's machine did not confirm that it was withdrawn, so it may still be \
                     typed there",
                ))
            }
            // A core that typed it just before it heard of this may not say
            // so, neither here nor on a host.
            Err(_) if withdrawn.load(Ordering::Acquire) => Err(delivery_unknown(
                "The message stopped being allowed while it waited to be typed, so it was \
                 withdrawn. It may or may not have been typed before that",
            )),
            Err(error) if error.code == "withdrawn" => Err(delivery_unknown(
                "The agent's machine heard nothing from the Mac while the message waited to be \
                 typed, so it was withdrawn. It may or may not have been typed before that",
            )),
            Err(error) => Err(control_failure(error)),
        }
    }

    /// The permanent id of the machine agent `id` runs on, if that is
    /// another one. Looked up before the agent is, so that a machine that
    /// takes another's name in between is not mistaken for it.
    fn machine_of(&self, client: &HcClient, id: &str) -> Result<Option<String>, Failure> {
        let (terminal, _) = self.find_to_type(client, id)?;
        let Some((name, _)) = terminal.address.split_once('/') else {
            return Ok(None);
        };
        let machines = client.machines().map_err(|error| core_failure(error, ""))?;
        machines
            .into_iter()
            .find(|machine| machine.name == name && machine.is_connected())
            .map(|machine| Some(machine.id))
            .ok_or_else(host_unreachable)
    }

    // --- Seen ---

    /// The user has looked at the turns up to `turn`.
    pub fn seen(&self, id: &str, turn: u64) -> Result<SeenReply, Failure> {
        let client = self.client()?;
        let (terminal, _) = self.find(&client, id)?;
        // A turn that came as a label is counted by whoever watches, and
        // by herdr-core not at all.
        let finished = self.hub.agent(id).and_then(|agent| agent.turn).unwrap_or(0);
        if turn > finished.max(terminal.turn) {
            return Err(failure(
                StatusCode::BAD_REQUEST,
                "bad_request",
                "This agent has not finished that many turns",
            ));
        }
        let seen = terminal.labels.get(labels::SEEN).and_then(|seen| seen.parse().ok());
        if seen.is_some_and(|seen: u64| seen >= turn) {
            return Ok(SeenReply { agent_id: id.to_owned(), seen_turn: seen.unwrap_or(turn) });
        }
        let label = BTreeMap::from([(labels::SEEN.to_owned(), turn.to_string())]);
        client
            .label(&terminal.address, &label)
            .map_err(|error| core_failure(error, &terminal.address))?;
        Ok(SeenReply { agent_id: id.to_owned(), seen_turn: turn })
    }
}

/// Whether an agent might run any of a message in a shell, as every one
/// does what starts with `!`. Any line may be taken for a message of its
/// own, and what an agent trims off first (a byte-order mark, in Pi) is not
/// always what Rust calls white space.
pub(crate) fn runs_in_a_shell(message: &str) -> bool {
    message.lines().any(|line| {
        // Skip all but what could be the message's first real character.
        let first =
            line.chars().find(|c| c.is_ascii_graphic() || c.is_alphanumeric() || *c == '！');
        matches!(first, Some('!' | '！'))
    })
}

pub(crate) fn session_over() -> Failure {
    failure(StatusCode::UNAUTHORIZED, "unauthorized", "This phone's session has ended")
}

/// Whether a phone may type into this terminal now: the agent must be
/// running, and, unless typing into `shells` is allowed, be what would
/// read it.
pub(crate) fn may_type(
    terminal: &HcTerminal,
    kind: AgentKind,
    shells: bool,
) -> Result<(), Failure> {
    if !terminal.is_live() {
        return Err(not_running());
    }
    if !shells && !is_the_agent(terminal, kind) {
        return Err(shell_input_off(
            "What runs in this terminal now is not the agent, so nothing can be typed into it from a phone",
        ));
    }
    Ok(())
}

pub(crate) fn not_in_shell_mode(screen: &str) -> Result<(), Failure> {
    if in_shell_mode(screen) {
        return Err(shell_input_off(
            "This agent is taking a shell command (its prompt is in ! mode)",
        ));
    }
    Ok(())
}

/// Whether what is typed into a running terminal would now reach a shell.
/// One that has ended takes nothing, which herdr-core sees to.
fn became_a_shell(client: &HcClient, address: &str, kind: AgentKind) -> bool {
    let Ok(terminal) = client.get(address) else {
        return false;
    };
    terminal.is_live()
        && (!is_the_agent(&terminal, kind)
            || client.read(address, 0).is_ok_and(|screen| in_shell_mode(&screen)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_an_agent_would_run_in_a_shell_is_recognised() {
        for message in [
            "!ls",
            " \t!ls",
            "！ls",
            "\u{feff}!ls",
            "\u{200b}\u{2060} !ls",
            "\u{a0}!ls",
            "hello\n!ls",
            "hello\r\n \u{feff}!ls",
            "\u{ad}\u{fe0f}!ls",
            "\u{feff}！ls",
        ] {
            assert!(runs_in_a_shell(&sanitize_message(message)), "{message:?}");
        }
        for message in ["hello!", "a !ls", "é!", "if (!x) {", "/help", "- !"] {
            assert!(!runs_in_a_shell(&sanitize_message(message)), "{message:?}");
        }
    }

    #[test]
    fn the_end_of_a_long_text_is_kept() {
        assert_eq!(end_of("a  \nb\n\n  \n", 100), ("a\nb".to_owned(), 0));
        assert_eq!(end_of("one\ntwo\nthree", 10), ("two\nthree".to_owned(), 1));
        assert_eq!(end_of("", 10), (String::new(), 0));
        let (text, cut) = end_of(&"é".repeat(100), 50);
        assert!(text.is_empty() && cut == 1);
    }
}
