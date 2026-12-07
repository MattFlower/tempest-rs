//! One running language server: the process, the handshake, and requests
//! and notifications over its standard input and output.
//!
//! Everything here blocks or runs on its own threads, so call it from a
//! background executor, never from the UI thread.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use crate::jsonrpc::{self, Decoder, Kind};
use crate::watched::{FileChange, Watchers};

/// Where a server is in its life. The names are the ones the UI shows and
/// Tempest 2 used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// Being downloaded or built; no process yet.
    Installing,
    /// Spawned, waiting for the answer to `initialize`.
    Starting,
    Ready,
    /// Ready, and busy indexing the project.
    Indexing,
    /// Crashed, or failed to install or initialize. Can be retried.
    Error,
    /// Stopped on purpose.
    Stopped,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Installing => "installing",
            Status::Starting => "starting",
            Status::Ready => "ready",
            Status::Indexing => "indexing",
            Status::Error => "error",
            Status::Stopped => "stopped",
        }
    }
}

/// What to run and what to tell it about the project.
#[derive(Clone, Debug, Default)]
pub struct SpawnConfig {
    /// The recipe's name, for messages: "rust-analyzer".
    pub name: String,
    /// Program and arguments.
    pub command: Vec<String>,
    /// The workspace, as a `file://` URI.
    pub root_uri: String,
    /// The last component of the workspace's path.
    pub workspace_folder_name: String,
    /// The language this process serves.
    pub language_id: String,
    pub env: BTreeMap<String, String>,
    /// The `PATH` to give the server, so it finds the user's toolchains.
    pub search_path: Option<String>,
    /// True when the server runs on another machine (e.g. over SSH via
    /// `herdr-core`). Omits the Mac's local `processId` from `initialize` so
    /// the remote server never monitors a non-existent or unrelated PID.
    pub remote: bool,
}

/// Lifecycle handle for a spawned language server process (local or remote).
pub trait TransportControl: Send + Sync + 'static {
    /// The server's process id on the machine where it runs, while alive;
    /// `None` once exited/reaped.
    fn pid(&self) -> Option<u32>;
    /// Non-blocking check for exit: `None` if still running, `Some(code)` once
    /// exited (`code` is `None` when killed by signal or unknown).
    fn try_wait(&self) -> Option<Option<i32>>;
    /// Forcefully end the server process.
    fn kill(&self);
}

/// Live stdio pipes and lifecycle control for a started language server.
pub struct SpawnedTransport {
    pub stdin: Box<dyn Write + Send>,
    pub stdout: Box<dyn Read + Send>,
    pub stderr: Option<Box<dyn Read + Send>>,
    pub control: Arc<dyn TransportControl>,
}

struct LocalControl {
    child: Mutex<Option<Child>>,
}

impl TransportControl for LocalControl {
    fn pid(&self) -> Option<u32> {
        self.child.lock().unwrap().as_ref().map(Child::id)
    }

    fn try_wait(&self) -> Option<Option<i32>> {
        let mut child = self.child.lock().unwrap();
        match child.as_mut().map(Child::try_wait) {
            Some(Ok(None)) => None,
            Some(Ok(Some(status))) => {
                child.take();
                Some(status.code())
            }
            Some(Err(_)) | None => Some(None),
        }
    }

    fn kill(&self) {
        if let Some(child) = self.child.lock().unwrap().as_mut() {
            let _ = child.kill();
        }
    }
}

/// What a server tells its owner. Called on the server's reader threads,
/// so each must return quickly.
pub trait Events: Send + Sync + 'static {
    fn status(&self, status: Status, error: Option<String>);
    /// `textDocument/publishDiagnostics`: the document and its diagnostics,
    /// as the server sent them.
    fn diagnostics(&self, uri: String, version: Option<i64>, diagnostics: Value);
    /// A line the server logged.
    fn log(&self, _line: &str) {}
}

/// Why a request got no result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RequestError {
    /// The server is not running, or stopped before answering.
    NotRunning(String),
    /// The server answered with an error.
    Refused {
        code: i64,
        message: String,
    },
    TimedOut,
    Cancelled,
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RequestError::NotRunning(why) => f.write_str(why),
            RequestError::Refused { code, message } => write!(f, "{code}: {message}"),
            RequestError::TimedOut => f.write_str("the language server did not answer in time"),
            RequestError::Cancelled => f.write_str("cancelled"),
        }
    }
}

impl std::error::Error for RequestError {}

type Answer = Result<Value, RequestError>;

/// How many messages may wait to be written to a server.
const OUTBOX_LIMIT: usize = 512;
/// How many log lines are kept for the status popover.
const LOG_LIMIT: usize = 200;
/// A server that cannot answer `initialize` in this long is not coming up.
const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(60);

struct Inner {
    name: String,
    events: Box<dyn Events>,
    /// Messages on their way to the server. A thread of their own writes
    /// them, so that a server that has stopped reading stalls no one.
    outbox: Mutex<Option<mpsc::SyncSender<Vec<u8>>>>,
    control: Arc<dyn TransportControl>,
    next_id: AtomicI64,
    pending: Mutex<HashMap<i64, mpsc::Sender<Answer>>>,
    capabilities: Mutex<Option<Value>>,
    status: Mutex<Status>,
    log: Mutex<VecDeque<String>>,
    /// Why the server was ended, when it was for failing; its exit then
    /// says that rather than that it exited.
    failure: Mutex<Option<String>>,
    /// The files it registered to hear about.
    watchers: Mutex<Watchers>,
    /// Itself, for work handed to another thread.
    this: std::sync::Weak<Inner>,
}

impl Inner {
    fn set_status(&self, status: Status, error: Option<String>) {
        {
            let mut current = self.status.lock().unwrap();
            if *current == status {
                return;
            }
            *current = status;
        }
        self.events.status(status, error);
    }

    /// Starting becomes ready, and is said; any other status is left.
    fn become_ready(&self) -> bool {
        {
            let mut current = self.status.lock().unwrap();
            if *current != Status::Starting {
                return false;
            }
            *current = Status::Ready;
        }
        self.events.status(Status::Ready, None);
        true
    }

    fn append_log(&self, line: &str) {
        {
            let mut log = self.log.lock().unwrap();
            log.push_back(line.to_owned());
            while log.len() > LOG_LIMIT {
                log.pop_front();
            }
        }
        self.events.log(line);
    }

    fn write(&self, message: &Value) -> Result<(), RequestError> {
        let mut outbox = self.outbox.lock().unwrap();
        let Some(sender) = outbox.as_ref() else {
            return Err(RequestError::NotRunning("Server not started".into()));
        };
        // The queue has an end: a server that has stopped reading would
        // otherwise have every edit of every document kept for it.
        match sender.try_send(jsonrpc::encode(message)) {
            Ok(()) => Ok(()),
            Err(mpsc::TrySendError::Full(_)) => {
                // Told nothing more, its documents would go stale while it
                // looked ready. It is ended and marked failed instead, so
                // that the strip offers to restart it, which tells it of
                // every open document afresh.
                *outbox = None;
                drop(outbox);
                let why = format!("{} stopped reading its messages and was ended", self.name);
                *self.failure.lock().unwrap() = Some(why.clone());
                // Said and ended from a thread of its own: the caller may
                // hold the registry's lock, which saying it takes.
                let inner = self.this.upgrade();
                let reason = why.clone();
                let _ = std::thread::Builder::new().name("lsp-stuck".into()).spawn(move || {
                    let Some(inner) = inner else {
                        return;
                    };
                    inner.append_log(&reason);
                    inner.set_status(Status::Error, Some(reason));
                    inner.control.kill();
                });
                Err(RequestError::NotRunning(why))
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                Err(RequestError::NotRunning(format!("{} is not running", self.name)))
            }
        }
    }

    fn dispatch(&self, message: Value) {
        match jsonrpc::kind(&message) {
            Kind::Response => {
                let Some(id) = message["id"].as_i64() else {
                    return;
                };
                let Some(waiter) = self.pending.lock().unwrap().remove(&id) else {
                    return;
                };
                let answer = match message.get("error").filter(|error| !error.is_null()) {
                    Some(error) => Err(RequestError::Refused {
                        code: error["code"].as_i64().unwrap_or(0),
                        message: error["message"].as_str().unwrap_or_default().to_owned(),
                    }),
                    None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
                };
                let _ = waiter.send(answer);
            }
            Kind::Notification => self.notification(&message),
            // The server asks something of the client. Nothing here needs a
            // real answer, but a server left without one can wait for ever.
            Kind::Request => {
                let result = match message["method"].as_str() {
                    // One (empty) setting per item asked about.
                    Some("workspace/configuration") => {
                        let asked = message["params"]["items"].as_array().map_or(0, Vec::len);
                        Value::Array(vec![Value::Null; asked])
                    }
                    Some("client/registerCapability") => {
                        self.watchers.lock().unwrap().register(&message["params"]);
                        Value::Null
                    }
                    Some("client/unregisterCapability") => {
                        self.watchers.lock().unwrap().unregister(&message["params"]);
                        Value::Null
                    }
                    _ => Value::Null,
                };
                let _ =
                    self.write(&json!({ "jsonrpc": "2.0", "id": message["id"], "result": result }));
            }
            Kind::Other => {}
        }
    }

    fn notification(&self, message: &Value) {
        let params = &message["params"];
        match message["method"].as_str().unwrap_or_default() {
            "textDocument/publishDiagnostics" => {
                if let Some(uri) = params["uri"].as_str() {
                    let version = params["version"].as_i64();
                    let diagnostics = match &params["diagnostics"] {
                        Value::Array(list) => Value::Array(list.clone()),
                        _ => Value::Array(Vec::new()),
                    };
                    self.events.diagnostics(uri.to_owned(), version, diagnostics);
                }
            }
            method @ ("window/logMessage" | "window/showMessage") => {
                if let Some(text) = params["message"].as_str() {
                    self.append_log(&format!("[{method}] {text}"));
                }
            }
            _ => {}
        }
    }

    /// The process is gone: nobody waiting will get an answer.
    fn exited(&self, code: Option<i32>) {
        *self.outbox.lock().unwrap() = None;
        let code = code.map_or("unknown".to_owned(), |code| code.to_string());
        let waiting: Vec<_> = self.pending.lock().unwrap().drain().collect();
        for (_, waiter) in waiting {
            let _ = waiter
                .send(Err(RequestError::NotRunning(format!("Server exited with code {code}"))));
        }
        if *self.status.lock().unwrap() != Status::Stopped {
            let failure = self.failure.lock().unwrap().clone();
            let why =
                failure.unwrap_or_else(|| format!("Server exited unexpectedly (code {code})"));
            self.set_status(Status::Error, Some(why));
        }
    }
}

/// A request that has been sent and not yet answered.
pub struct Request {
    inner: Arc<Inner>,
    id: i64,
    answer: mpsc::Receiver<Answer>,
}

impl Request {
    /// Wait for the answer. One that does not come in time is cancelled.
    pub fn wait(self, timeout: Duration) -> Answer {
        match self.answer.recv_timeout(timeout) {
            Ok(answer) => answer,
            Err(RecvTimeoutError::Timeout) => {
                self.cancel();
                Err(RequestError::TimedOut)
            }
            Err(RecvTimeoutError::Disconnected) => Err(RequestError::Cancelled),
        }
    }

    /// Give up on the answer and tell the server to stop working on it.
    /// Worth doing for completions, which are asked for on every keystroke.
    pub fn cancel(&self) {
        if self.inner.pending.lock().unwrap().remove(&self.id).is_some() {
            let _ = self.inner.write(
                &json!({ "jsonrpc": "2.0", "method": "$/cancelRequest", "params": { "id": self.id } }),
            );
        }
    }
}

/// A handle to a running server. Clones share the one process.
#[derive(Clone)]
pub struct ServerProcess {
    inner: Arc<Inner>,
}

/// Every server process started and not yet seen to end, whether or not
/// it has finished starting.
fn live() -> &'static Mutex<Vec<std::sync::Weak<Inner>>> {
    static LIVE: std::sync::OnceLock<Mutex<Vec<std::sync::Weak<Inner>>>> =
        std::sync::OnceLock::new();
    LIVE.get_or_init(Default::default)
}

/// End every server process now, without the protocol's goodbye: for
/// when the app is quitting and has no time to wait. Those still being
/// started are ended too.
pub fn kill_all() {
    let mut live = live().lock().unwrap();
    for inner in live.drain(..).filter_map(|inner| inner.upgrade()) {
        *inner.status.lock().unwrap() = Status::Stopped;
        inner.control.kill();
    }
}

/// Write each message to the server as it comes, until either end goes.
fn write_messages(mut pipe: Box<dyn Write + Send>, messages: mpsc::Receiver<Vec<u8>>) {
    for message in messages {
        if pipe.write_all(&message).and_then(|()| pipe.flush()).is_err() {
            break;
        }
    }
}

impl ServerProcess {
    /// Spawn the server locally and run the `initialize` handshake. Returns
    /// once the server is ready for documents.
    pub fn start(config: SpawnConfig, events: Box<dyn Events>) -> Result<ServerProcess, String> {
        let name = config.name.clone();
        let fail = |events: &dyn Events, message: String| {
            events.status(Status::Error, Some(message.clone()));
            Err(message)
        };
        events.status(Status::Starting, None);
        let Some((program, arguments)) = config.command.split_first() else {
            return fail(events.as_ref(), format!("Failed to spawn {name}: no command"));
        };
        let mut command = Command::new(program);
        command
            .args(arguments)
            .envs(&config.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(search_path) = &config.search_path {
            command.env("PATH", search_path);
        }
        crate::keep_only_standard_descriptors(&mut command);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => return fail(events.as_ref(), format!("Failed to spawn {name}: {error}")),
        };
        let (Some(stdin), Some(stdout), stderr) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            let _ = child.kill();
            let _ = child.wait();
            return fail(events.as_ref(), format!("Failed to spawn {name}: stdio not piped"));
        };
        let transport = SpawnedTransport {
            stdin: Box::new(stdin),
            stdout: Box::new(stdout),
            stderr: stderr.map(|s| Box::new(s) as Box<dyn Read + Send>),
            control: Arc::new(LocalControl { child: Mutex::new(Some(child)) }),
        };
        Self::start_with_transport_already_starting(config, transport, events)
    }

    /// Run the `initialize` handshake over an already-spawned transport (such
    /// as a remote language server bridged over `herdr-core`). Returns once
    /// the server is ready for documents.
    pub fn start_with_transport(
        config: SpawnConfig,
        transport: SpawnedTransport,
        events: Box<dyn Events>,
    ) -> Result<ServerProcess, String> {
        events.status(Status::Starting, None);
        Self::start_with_transport_already_starting(config, transport, events)
    }

    fn start_with_transport_already_starting(
        config: SpawnConfig,
        transport: SpawnedTransport,
        events: Box<dyn Events>,
    ) -> Result<ServerProcess, String> {
        let name = config.name.clone();
        let SpawnedTransport { stdin, mut stdout, stderr, control } = transport;
        let outbox = {
            let (outbox, messages) = mpsc::sync_channel::<Vec<u8>>(OUTBOX_LIMIT);
            std::thread::spawn(move || write_messages(stdin, messages));
            Some(outbox)
        };
        let inner = Arc::new_cyclic(|this| Inner {
            name: name.clone(),
            events,
            outbox: Mutex::new(outbox),
            control,
            next_id: AtomicI64::new(1),
            pending: Mutex::new(HashMap::new()),
            capabilities: Mutex::new(None),
            status: Mutex::new(Status::Starting),
            log: Mutex::new(VecDeque::new()),
            failure: Mutex::new(None),
            watchers: Mutex::new(Watchers::default()),
            this: this.clone(),
        });

        live().lock().unwrap().push(Arc::downgrade(&inner));
        if let Some(stderr) = stderr {
            let inner = inner.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    let line = line.trim_end();
                    if !line.is_empty() {
                        inner.append_log(line);
                    }
                }
            });
        }
        {
            let inner = inner.clone();
            std::thread::spawn(move || {
                let mut decoder = Decoder::new();
                let mut chunk = [0u8; 64 * 1024];
                loop {
                    match stdout.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(read) => {
                            for message in decoder.push(&chunk[..read]) {
                                inner.dispatch(message);
                            }
                        }
                        Err(error) => {
                            inner.append_log(&format!("stdout read error: {error}"));
                            break;
                        }
                    }
                }
                // Output closed: the process is finishing. Reap it, leaving
                // it where `kill` can reach it for as long as that takes: a
                // server may close its output and stay.
                let code = loop {
                    match inner.control.try_wait() {
                        Some(code) => break code,
                        None => std::thread::sleep(Duration::from_millis(50)),
                    }
                };
                live().lock().unwrap().retain(|other| {
                    other.upgrade().is_some_and(|other| !Arc::ptr_eq(&other, &inner))
                });
                inner.exited(code);
            });
        }

        let server = ServerProcess { inner };
        let process_id = if config.remote { Value::Null } else { json!(std::process::id()) };
        let initialize = json!({
            "processId": process_id,
            "clientInfo": { "name": "tempest", "version": "1.0" },
            "locale": "en",
            "rootUri": config.root_uri,
            "capabilities": client_capabilities(),
            "workspaceFolders": [{ "uri": config.root_uri, "name": config.workspace_folder_name }],
            "initializationOptions": initialization_options(),
        });
        match server
            .request("initialize", initialize)
            .and_then(|request| request.wait(INITIALIZE_TIMEOUT))
        {
            Ok(result) => {
                let capabilities = result.get("capabilities").cloned().unwrap_or_else(|| json!({}));
                *server.inner.capabilities.lock().unwrap() = Some(capabilities);
                server.notify("initialized", json!({}));
                // Only from starting: one that failed or ended meanwhile
                // is not ready.
                if !server.inner.become_ready() {
                    let message = server.inner.failure.lock().unwrap().clone();
                    let message = message.unwrap_or_else(|| format!("{name} ended while starting"));
                    server.kill();
                    return Err(message);
                }
                Ok(server)
            }
            Err(error) => {
                let message = format!("{name} failed to initialize: {error}");
                server.kill();
                server.inner.set_status(Status::Error, Some(message.clone()));
                Err(message)
            }
        }
    }

    pub fn status(&self) -> Status {
        *self.inner.status.lock().unwrap()
    }

    /// The server's process id while its process is running: `None` once
    /// it has been reaped, when the number may already belong to another.
    pub fn pid(&self) -> Option<u32> {
        self.inner.control.pid()
    }

    /// What the server said it can do, from its answer to `initialize`.
    pub fn capabilities(&self) -> Option<Value> {
        self.inner.capabilities.lock().unwrap().clone()
    }

    pub fn log_lines(&self) -> Vec<String> {
        self.inner.log.lock().unwrap().iter().cloned().collect()
    }

    /// Send a request. The answer is collected with [`Request::wait`].
    pub fn request(&self, method: &str, params: Value) -> Result<Request, RequestError> {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, answer) = mpsc::channel();
        self.inner.pending.lock().unwrap().insert(id, sender);
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        if let Err(error) = self.inner.write(&message) {
            self.inner.pending.lock().unwrap().remove(&id);
            return Err(error);
        }
        Ok(Request { inner: self.inner.clone(), id, answer })
    }

    /// Send a request and wait for its answer.
    pub fn call(&self, method: &str, params: Value, timeout: Duration) -> Answer {
        self.request(method, params)?.wait(timeout)
    }

    /// Tell the server of files changed on disk by Tempest itself. One
    /// that registered watchers hears of those they cover; one that did
    /// not hears of them all if `unasked` is set, and of none otherwise.
    /// Returns whether anything was sent.
    pub fn files_changed(&self, changes: &[(String, FileChange)], unasked: bool) -> bool {
        let changes: Vec<_> = {
            let watchers = self.inner.watchers.lock().unwrap();
            if !watchers.any() && !unasked {
                return false;
            }
            changes
                .iter()
                .filter(|(path, change)| !watchers.any() || watchers.covers(path, *change))
                .cloned()
                .collect()
        };
        if changes.is_empty() {
            return false;
        }
        self.notify("workspace/didChangeWatchedFiles", crate::watched::notification(&changes));
        true
    }

    pub fn notify(&self, method: &str, params: Value) {
        let _ = self.inner.write(&json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    fn kill(&self) {
        self.inner.control.kill();
    }

    /// Shut the server down as the protocol asks: `shutdown`, then `exit`.
    /// One that does not go is killed.
    /// Nothing here waits: the caller may be the main thread.
    pub fn stop(&self) {
        // First, so the exit that follows is not taken for a crash.
        self.inner.set_status(Status::Stopped, None);
        let server = self.clone();
        std::thread::spawn(move || server.stop_and_wait());
    }

    /// The same, returning once the server is gone: two seconds at most.
    pub fn stop_and_wait(&self) {
        self.inner.set_status(Status::Stopped, None);
        let _ = self.call("shutdown", Value::Null, Duration::from_millis(1500));
        self.notify("exit", Value::Null);
        let gone = || self.inner.control.try_wait().is_some();
        for _ in 0..10 {
            if gone() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        self.kill();
    }
}

/// What the client can do. Beyond listing features, this shapes answers:
/// hierarchical document symbols, rename preparation, snippet completions.
/// Features Tempest does not use are left out, so servers do not compute
/// what would be thrown away.
fn client_capabilities() -> Value {
    json!({
        "textDocument": {
            "synchronization": {
                "dynamicRegistration": false, "willSave": false, "willSaveWaitUntil": false, "didSave": false,
            },
            "hover": { "dynamicRegistration": false, "contentFormat": ["markdown", "plaintext"] },
            "definition": { "dynamicRegistration": false, "linkSupport": false },
            "publishDiagnostics": {
                "relatedInformation": true,
                "versionSupport": true,
                "dataSupport": true,
            },
            "completion": {
                "dynamicRegistration": false,
                "contextSupport": true,
                "completionItem": {
                    "snippetSupport": true,
                    "commitCharactersSupport": false,
                    "documentationFormat": ["markdown", "plaintext"],
                    "deprecatedSupport": true,
                    "insertReplaceSupport": false,
                    "resolveSupport": { "properties": ["documentation", "detail"] },
                    "insertTextModeSupport": { "valueSet": [1] },
                },
            },
            "references": { "dynamicRegistration": false },
            "callHierarchy": { "dynamicRegistration": false },
            "documentSymbol": {
                "dynamicRegistration": false,
                "hierarchicalDocumentSymbolSupport": true,
                "symbolKind": { "valueSet": (1..=26).collect::<Vec<u8>>() },
            },
            "rename": {
                "dynamicRegistration": false,
                "prepareSupport": true,
                "prepareSupportDefaultBehavior": 1,
                "honorsChangeAnnotations": false,
            },
            "signatureHelp": {
                "dynamicRegistration": false,
                "signatureInformation": {
                    "documentationFormat": ["markdown", "plaintext"],
                    "parameterInformation": { "labelOffsetSupport": true },
                    "activeParameterSupport": true,
                },
                "contextSupport": true,
            },
            "inlayHint": { "dynamicRegistration": false, "resolveSupport": { "properties": [] } },
            "codeAction": {
                "dynamicRegistration": false,
                "codeActionLiteralSupport": {
                    "codeActionKind": {
                        "valueSet": [
                            "", "quickfix", "refactor", "refactor.extract", "refactor.inline",
                            "refactor.rewrite", "source", "source.organizeImports", "source.fixAll",
                        ],
                    },
                },
                "isPreferredSupport": true,
                "disabledSupport": false,
                "dataSupport": true,
                "resolveSupport": { "properties": ["edit"] },
                "honorsChangeAnnotations": false,
            },
            "executeCommand": { "dynamicRegistration": false },
            "formatting": { "dynamicRegistration": false },
            "rangeFormatting": { "dynamicRegistration": false },
            "onTypeFormatting": { "dynamicRegistration": false },
        },
        "workspace": {
            "workspaceFolders": true,
            // Told of the files Tempest itself changes; it does not watch
            // the workspace for a server, which keeps watching itself.
            "didChangeWatchedFiles": { "dynamicRegistration": false },
            "configuration": false,
            "workspaceEdit": {
                "documentChanges": true,
                "resourceOperations": ["create", "rename", "delete"],
                "failureHandling": "abort",
            },
        },
    })
}

/// Options for the TypeScript server; others ignore what they do not know.
fn initialization_options() -> Value {
    json!({
        "hostInfo": "tempest",
        "disableAutomaticTypingAcquisition": true,
        "tsserver": { "useSyntaxServer": "never" },
        "preferences": {
            "providePrefixAndSuffixTextForRename": true,
            "allowRenameOfImportPath": true,
            "includeCompletionsForModuleExports": true,
            "includeCompletionsWithInsertText": true,
            "includeAutomaticOptionalChainCompletions": true,
            "includeCompletionsWithSnippetText": true,
            "includeInlayParameterNameHints": "literals",
            "includeInlayParameterNameHintsWhenArgumentMatchesName": false,
            "includeInlayFunctionParameterTypeHints": true,
            "includeInlayVariableTypeHints": false,
            "includeInlayPropertyDeclarationTypeHints": false,
            "includeInlayFunctionLikeReturnTypeHints": true,
            "includeInlayEnumMemberValueHints": true,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_client_asks_for_the_call_hierarchy() {
        let capabilities = client_capabilities();
        let document = &capabilities["textDocument"];
        assert_eq!(document["callHierarchy"], json!({ "dynamicRegistration": false }));
        assert_eq!(document["references"], json!({ "dynamicRegistration": false }));
    }
}
