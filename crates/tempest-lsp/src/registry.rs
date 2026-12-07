//! The language servers that are running: one per workspace and recipe,
//! started the first time a file of its language is opened.
//!
//! Opening a document returns at once. Installing and starting the server
//! happen on a thread of their own, and the documents opened meanwhile are
//! replayed to it when it is ready, with whatever text they have by then.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use parking_lot::RwLock;
use serde_json::{Value, json};

use crate::documents::DocumentStore;
use crate::install::Installer;
use crate::memory::{self, Sample};
use crate::recipes::{Installer as Spec, Recipe};
use crate::remote::RemoteHost;
use crate::server::{Events, RequestError, ServerProcess, SpawnConfig, Status};
use crate::watched::FileChange;

/// What the UI shows about one server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerState {
    /// `<workspace path>::<recipe name>`.
    pub id: String,
    pub workspace_path: String,
    /// The language that first asked for this server.
    pub language_id: String,
    pub server_name: String,
    pub status: Status,
    pub pid: Option<u32>,
    pub last_error: Option<String>,
    pub restart_count: u32,
    /// Whether this server advertises `documentFormattingProvider`, once ready.
    pub advertises_formatting: Option<bool>,
}

/// What the registry tells its owner. Called from background threads.
pub trait RegistryEvents: Send + Sync + 'static {
    fn state(&self, state: ServerState);
    fn diagnostics(&self, server_id: String, uri: String, version: Option<i64>, diagnostics: Value);
}

struct Entry {
    workspace_path: String,
    language_id: String,
    recipe: &'static Recipe,
    /// `None` while the binary is being installed.
    process: Option<ServerProcess>,
    documents: DocumentStore,
    status: Status,
    last_error: Option<String>,
    restart_count: u32,
    /// Raised by stop and restart, so work begun for an earlier life of
    /// the entry can tell it has been overtaken and must change nothing.
    generation: u64,
}

struct Inner {
    recipes: &'static [Recipe],
    installer: Installer,
    search_path: String,
    remote: RwLock<Option<Arc<dyn RemoteHost>>>,
    events: Box<dyn RegistryEvents>,
    servers: Mutex<BTreeMap<String, Entry>>,
    /// What was last announced for each server, so nothing is said twice.
    announced: Mutex<BTreeMap<String, ServerState>>,
}

fn entry_id(workspace_path: &str, recipe: &Recipe) -> String {
    format!("{workspace_path}::{}", recipe.name)
}

fn state_of(id: &str, entry: &Entry) -> ServerState {
    let advertises_formatting = matches!(entry.status, Status::Ready | Status::Indexing)
        .then(|| {
            entry
                .process
                .as_ref()
                .and_then(ServerProcess::capabilities)
                .map(|caps| crate::edits::advertises_formatting(&caps, false))
        })
        .flatten();
    ServerState {
        id: id.to_owned(),
        workspace_path: entry.workspace_path.clone(),
        language_id: entry.language_id.clone(),
        server_name: entry.recipe.name.to_owned(),
        status: entry.status,
        pid: entry.process.as_ref().and_then(ServerProcess::pid),
        last_error: entry.last_error.clone(),
        restart_count: entry.restart_count,
        advertises_formatting,
    }
}

fn first_status(workspace_path: &str, recipe: &Recipe) -> Status {
    // Servers on SSH hosts are never auto-installed, and local system servers
    // have nothing to install either.
    if crate::parse_host_path(workspace_path).is_some()
        || matches!(recipe.installer, Spec::System { .. })
    {
        Status::Starting
    } else {
        Status::Installing
    }
}

/// A server's status changes and diagnostics, passed on only while the
/// process they come from is still the entry's current one.
struct Forward {
    inner: Arc<Inner>,
    id: String,
    generation: u64,
}

impl Events for Forward {
    fn status(&self, status: Status, error: Option<String>) {
        let state = {
            let mut servers = self.inner.servers.lock().unwrap();
            let Some(entry) = servers.get_mut(&self.id).filter(|e| e.generation == self.generation)
            else {
                return;
            };
            entry.status = status;
            if error.is_some() {
                entry.last_error = error;
            }
            if status == Status::Ready {
                entry.last_error = None;
            }
            state_of(&self.id, entry)
        };
        self.inner.announce(state);
    }

    fn diagnostics(&self, uri: String, version: Option<i64>, diagnostics: Value) {
        let current = {
            let servers = self.inner.servers.lock().unwrap();
            servers.get(&self.id).is_some_and(|entry| entry.generation == self.generation)
        };
        if !current {
            return;
        }
        self.inner.events.diagnostics(self.id.clone(), uri, version, diagnostics);
    }
}

impl Inner {
    /// Tell the owner a server's state, unless it already knows.
    fn announce(&self, state: ServerState) {
        {
            let mut announced = self.announced.lock().unwrap();
            if announced.get(&state.id) == Some(&state) {
                return;
            }
            if state.status == Status::Stopped {
                announced.remove(&state.id);
            } else {
                announced.insert(state.id.clone(), state.clone());
            }
        }
        self.events.state(state);
    }

    /// Change an entry, if this is still its current life, and announce it.
    fn update(&self, id: &str, generation: u64, change: impl FnOnce(&mut Entry)) -> bool {
        let state = {
            let mut servers = self.servers.lock().unwrap();
            let Some(entry) = servers.get_mut(id).filter(|entry| entry.generation == generation)
            else {
                return false;
            };
            change(entry);
            state_of(id, entry)
        };
        self.announce(state);
        true
    }

    /// Install if need be, start, shake hands, and replay the open documents.
    fn install_and_start(self: Arc<Self>, id: String, generation: u64) {
        let Some((recipe, workspace_path, language_id)) = ({
            let servers = self.servers.lock().unwrap();
            servers.get(&id).filter(|entry| entry.generation == generation).map(|entry| {
                (entry.recipe, entry.workspace_path.clone(), entry.language_id.clone())
            })
        }) else {
            return;
        };
        let fail = |message: String| {
            self.update(&id, generation, |entry| {
                entry.status = Status::Error;
                entry.last_error = Some(message);
                entry.process = None;
            });
        };

        let process =
            if let Some((machine, remote_workspace)) = crate::parse_host_path(&workspace_path) {
                let Some(remote) = self.remote.read().clone() else {
                    return fail(
                    "Language servers on SSH hosts require herdr-core (hc), which is not running."
                        .to_owned(),
                );
                };
                let binary = match remote.resolve_binary(machine, remote_workspace, recipe) {
                    Ok(binary) => binary,
                    Err(error) => return fail(error),
                };
                if !self.update(&id, generation, |entry| entry.status = Status::Starting) {
                    return;
                }
                let mut command = vec![binary];
                command.extend(recipe.args.iter().map(|arg| arg.to_string()));
                let folder = Path::new(remote_workspace)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let config = SpawnConfig {
                    name: recipe.name.to_owned(),
                    command,
                    root_uri: crate::file_uri(remote_workspace),
                    workspace_folder_name: folder,
                    language_id,
                    env: BTreeMap::new(),
                    search_path: None,
                    remote: true,
                };
                let transport = match remote.spawn(machine, remote_workspace, &config) {
                    Ok(transport) => transport,
                    Err(error) => return fail(error),
                };
                let still_current = self
                    .servers
                    .lock()
                    .unwrap()
                    .get(&id)
                    .is_some_and(|entry| entry.generation == generation);
                if !still_current {
                    transport.control.kill();
                    return;
                }
                let forward = Forward { inner: self.clone(), id: id.clone(), generation };
                match ServerProcess::start_with_transport(config, transport, Box::new(forward)) {
                    Ok(process) => process,
                    Err(error) => return fail(error),
                }
            } else {
                let binary = match self.installer.resolve(recipe, &|_| {}) {
                    Ok(binary) => binary,
                    Err(error) => return fail(error),
                };
                if !self.update(&id, generation, |entry| entry.status = Status::Starting) {
                    return;
                }
                let mut command = vec![binary.to_string_lossy().into_owned()];
                command.extend(recipe.args.iter().map(|arg| arg.to_string()));
                let folder = Path::new(&workspace_path)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let config = SpawnConfig {
                    name: recipe.name.to_owned(),
                    command,
                    root_uri: crate::file_uri(&workspace_path),
                    workspace_folder_name: folder,
                    language_id,
                    env: BTreeMap::new(),
                    search_path: Some(self.search_path.clone()),
                    remote: false,
                };
                let forward = Forward { inner: self.clone(), id: id.clone(), generation };
                match ServerProcess::start(config, Box::new(forward)) {
                    Ok(process) => process,
                    Err(error) => return fail(error),
                }
            };

        // Hand the process to the entry and tell it about every open
        // document, under one lock so no change slips between the two.
        let mut servers = self.servers.lock().unwrap();
        match servers.get_mut(&id).filter(|entry| entry.generation == generation) {
            Some(entry) => {
                for document in entry.documents.all() {
                    process.notify(
                        "textDocument/didOpen",
                        json!({ "textDocument": {
                            "uri": document.uri,
                            "languageId": document.language_id,
                            "version": document.version,
                            "text": document.text,
                        }}),
                    );
                }
                entry.process = Some(process);
                let state = state_of(&id, entry);
                drop(servers);
                self.announce(state);
            }
            // Stopped or restarted while starting: this process is not wanted.
            None => {
                drop(servers);
                process.stop();
            }
        }
    }
}

/// The document snapshot sent atomically with a request in
/// [`Registry::request_with_text`].
#[derive(Clone, Copy, Debug)]
pub struct DocumentSnapshot<'a> {
    pub workspace_path: &'a str,
    pub uri: &'a str,
    pub language_id: &'a str,
    pub text: &'a str,
}

/// The running servers. Clones share them.
#[derive(Clone)]
pub struct Registry {
    inner: Arc<Inner>,
}

/// A number no other start of any server has had: an entry stopped and
/// made again must not be mistaken for the one whose start is still
/// under way.
fn next_generation() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl Registry {
    pub fn new(
        recipes: &'static [Recipe],
        installer: Installer,
        search_path: String,
        events: Box<dyn RegistryEvents>,
    ) -> Registry {
        let inner = Inner {
            recipes,
            installer,
            search_path,
            remote: RwLock::new(None),
            events,
            servers: Mutex::default(),
            announced: Mutex::default(),
        };
        Registry { inner: Arc::new(inner) }
    }

    /// Attach or replace the remote host backend used for `ssh://<machine>/…`
    /// workspaces (e.g. when `herdr-core` connects or reconnects).
    pub fn set_remote_host(&self, remote: Option<Arc<dyn RemoteHost>>) {
        *self.inner.remote.write() = remote;
    }

    /// Builder form of [`Self::set_remote_host`].
    pub fn with_remote_host(self, remote: Arc<dyn RemoteHost>) -> Self {
        self.set_remote_host(Some(remote));
        self
    }

    fn recipe(&self, language_id: &str) -> Option<&'static Recipe> {
        self.inner.recipes.iter().find(|recipe| recipe.language_ids.contains(&language_id))
    }

    fn begin(&self, id: String, generation: u64) {
        let inner = self.inner.clone();
        std::thread::spawn(move || inner.install_and_start(id, generation));
    }

    /// Every server's state, for the status popover.
    pub fn states(&self) -> Vec<ServerState> {
        self.inner.servers.lock().unwrap().iter().map(|(id, entry)| state_of(id, entry)).collect()
    }

    /// The stable id of the server for a language in a workspace, whether or
    /// not it is currently running.
    pub fn server_id(&self, workspace_path: &str, language_id: &str) -> Option<String> {
        Some(entry_id(workspace_path, self.recipe(language_id)?))
    }

    /// The current process generation of the server for a language in a
    /// workspace, incremented on every restart.
    pub fn generation(&self, workspace_path: &str, language_id: &str) -> Option<u64> {
        let id = entry_id(workspace_path, self.recipe(language_id)?);
        self.inner.servers.lock().unwrap().get(&id).map(|entry| entry.generation)
    }

    /// The server for a language in a workspace, if one has been asked for.
    pub fn state(&self, workspace_path: &str, language_id: &str) -> Option<ServerState> {
        let id = entry_id(workspace_path, self.recipe(language_id)?);
        self.inner.servers.lock().unwrap().get(&id).map(|entry| state_of(&id, entry))
    }

    /// A document was opened. Starts the language's server if it is not
    /// running. Returns false when no server is known for the language.
    pub fn did_open(
        &self,
        workspace_path: &str,
        uri: &str,
        language_id: &str,
        version: i64,
        text: &str,
    ) -> bool {
        let Some(recipe) = self.recipe(language_id) else {
            return false;
        };
        let id = entry_id(workspace_path, recipe);
        let mut started = None;
        {
            let mut servers = self.inner.servers.lock().unwrap();
            let entry = servers.entry(id.clone()).or_insert_with(|| {
                let generation = next_generation();
                started = Some(generation);
                Entry {
                    workspace_path: workspace_path.to_owned(),
                    language_id: language_id.to_owned(),
                    recipe,
                    process: None,
                    documents: DocumentStore::new(),
                    status: first_status(workspace_path, recipe),
                    last_error: None,
                    restart_count: 0,
                    generation,
                }
            });
            // Recorded whatever the server's state, so a change made while
            // it is still installing reaches it when it is ready.
            // A second tab on a file the server already has open is not
            // news to it: a document is opened once.
            let first = entry.documents.open(uri, language_id, version, text);
            if let (true, Status::Ready | Status::Indexing, Some(process)) =
                (first, entry.status, &entry.process)
            {
                process.notify(
                    "textDocument/didOpen",
                    json!({ "textDocument": {
                        "uri": uri, "languageId": language_id, "version": version, "text": text,
                    }}),
                );
            }
            if started.is_some() {
                let state = state_of(&id, entry);
                drop(servers);
                self.inner.announce(state);
            }
        }
        if let Some(generation) = started {
            self.begin(id, generation);
        }
        true
    }

    /// A document's text changed. Sent whole: every server accepts that.
    /// The version sent is the one given, or the next after the last sent
    /// if that is not later.
    pub fn did_change(
        &self,
        workspace_path: &str,
        uri: &str,
        language_id: &str,
        version: i64,
        text: &str,
    ) {
        let Some(recipe) = self.recipe(language_id) else {
            return;
        };
        let mut servers = self.inner.servers.lock().unwrap();
        let Some(entry) = servers.get_mut(&entry_id(workspace_path, recipe)) else {
            return;
        };
        let Some(version) = entry.documents.update(uri, version, text) else {
            return;
        };
        if let (Status::Ready | Status::Indexing, Some(process)) = (entry.status, &entry.process) {
            process.notify(
                "textDocument/didChange",
                json!({
                    "textDocument": { "uri": uri, "version": version },
                    "contentChanges": [{ "text": text }],
                }),
            );
        }
    }

    /// One of a document's openers closed it. The server is told when the
    /// last has.
    pub fn did_close(&self, workspace_path: &str, uri: &str, language_id: &str) {
        let Some(recipe) = self.recipe(language_id) else {
            return;
        };
        let mut servers = self.inner.servers.lock().unwrap();
        let Some(entry) = servers.get_mut(&entry_id(workspace_path, recipe)) else {
            return;
        };
        // Another tab may still have it open, and go on changing it.
        if !entry.documents.close(uri) {
            return;
        }
        if let (Status::Ready | Status::Indexing, Some(process)) = (entry.status, &entry.process) {
            process.notify("textDocument/didClose", json!({ "textDocument": { "uri": uri } }));
        }
    }

    /// The version of an open document the server was last told (or will
    /// be, when it is ready). An answer of the server's is about that
    /// version, or an earlier one.
    pub fn document_version(
        &self,
        workspace_path: &str,
        language_id: &str,
        uri: &str,
    ) -> Option<i64> {
        let id = entry_id(workspace_path, self.recipe(language_id)?);
        let servers = self.inner.servers.lock().unwrap();
        Some(servers.get(&id)?.documents.get(uri)?.version)
    }

    /// The process serving a language in a workspace, if it is ready.
    pub fn ready_process(&self, workspace_path: &str, language_id: &str) -> Option<ServerProcess> {
        let id = entry_id(workspace_path, self.recipe(language_id)?);
        let servers = self.inner.servers.lock().unwrap();
        let entry = servers.get(&id)?;
        matches!(entry.status, Status::Ready | Status::Indexing).then(|| entry.process.clone())?
    }

    /// Across every ready server that handles `language_id`, whether any
    /// advertises `documentFormattingProvider`: `Some(true)` if at least one
    /// does, `Some(false)` if at least one is running and none do, or `None`
    /// when no ready server is running for the language yet.
    pub fn any_running_server_advertises_formatting(&self, language_id: &str) -> Option<bool> {
        let servers = self.inner.servers.lock().unwrap();
        let mut saw_any = false;
        for entry in servers.values() {
            if !entry.recipe.language_ids.contains(&language_id) {
                continue;
            }
            if !matches!(entry.status, Status::Ready | Status::Indexing) {
                continue;
            }
            let Some(process) = &entry.process else {
                continue;
            };
            saw_any = true;
            if process
                .capabilities()
                .is_some_and(|caps| crate::edits::advertises_formatting(&caps, false))
            {
                return Some(true);
            }
        }
        saw_any.then_some(false)
    }

    /// Ask the language's server something. `None` when there is no ready
    /// server; the request's own failures come back as `Some(Err(..))`.
    pub fn request(
        &self,
        workspace_path: &str,
        language_id: &str,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Option<Result<Value, RequestError>> {
        let process = self.ready_process(workspace_path, language_id)?;
        Some(process.call(method, params, timeout))
    }

    /// Ask the language's server something it must advertise
    /// `capability` for. Fails, saying why, when no server is ready, it
    /// does not advertise it, or the request fails.
    fn ask(
        &self,
        workspace_path: &str,
        language_id: &str,
        capability: &str,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let process = self
            .ready_process(workspace_path, language_id)
            .ok_or_else(|| format!("no language server is ready for {language_id}"))?;
        let capabilities = process.capabilities().unwrap_or_default();
        if !crate::features::advertises(&capabilities, capability) {
            return Err(format!("the {language_id} server does not offer {method}"));
        }
        process.call(method, params, timeout).map_err(|error| format!("{method}: {error}"))
    }

    /// The calls into whatever is at a place in a document, one hop out:
    /// `textDocument/prepareCallHierarchy`, then
    /// `callHierarchy/incomingCalls` for the first item it names. Empty
    /// when there is nothing callable there. Blocks for up to `timeout`
    /// per request, so call it off the main thread; the document should
    /// be open, as most servers answer only about those.
    pub fn incoming_calls_at(
        &self,
        workspace_path: &str,
        language_id: &str,
        uri: &str,
        line: u64,
        character: u64,
        timeout: Duration,
    ) -> Result<Vec<crate::features::IncomingCall>, String> {
        let prepared = self.ask(
            workspace_path,
            language_id,
            "callHierarchyProvider",
            "textDocument/prepareCallHierarchy",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": character },
            }),
            timeout,
        )?;
        let Some(item) = crate::features::call_hierarchy_items(&prepared).into_iter().next() else {
            return Ok(Vec::new());
        };
        let answer = self.ask(
            workspace_path,
            language_id,
            "callHierarchyProvider",
            "callHierarchy/incomingCalls",
            json!({ "item": item.raw }),
            timeout,
        )?;
        Ok(crate::features::incoming_calls(&answer))
    }

    /// The references to whatever is at a place in a document, leaving
    /// out its declaration. Blocks like [`Registry::incoming_calls_at`].
    pub fn references_at(
        &self,
        workspace_path: &str,
        language_id: &str,
        uri: &str,
        line: u64,
        character: u64,
        timeout: Duration,
    ) -> Result<Vec<crate::features::Place>, String> {
        let answer = self.ask(
            workspace_path,
            language_id,
            "referencesProvider",
            "textDocument/references",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": character },
                "context": { "includeDeclaration": false },
            }),
            timeout,
        )?;
        Ok(crate::features::places(&answer))
    }

    /// Update `uri` to `text` and enqueue `method` with `params` under the
    /// same lock so no other `didChange` can slip between the snapshot and
    /// the request. If `still_current` returns `false` once the lock is held,
    /// nothing is sent and `None` is returned. Waiting for the reply happens
    /// after releasing the lock.
    pub fn request_with_text(
        &self,
        snapshot: DocumentSnapshot<'_>,
        method: &str,
        params: Value,
        timeout: Duration,
        still_current: impl FnOnce() -> bool,
    ) -> Option<Result<Value, RequestError>> {
        let request = {
            let recipe = self.recipe(snapshot.language_id)?;
            let mut servers = self.inner.servers.lock().unwrap();
            if !still_current() {
                return None;
            }
            let entry = servers.get_mut(&entry_id(snapshot.workspace_path, recipe))?;
            if !matches!(entry.status, Status::Ready | Status::Indexing) {
                return None;
            }
            let process = entry.process.as_ref()?.clone();
            if entry.documents.get(snapshot.uri).is_some_and(|doc| doc.text != snapshot.text) {
                let next_version =
                    entry.documents.get(snapshot.uri).map_or(1, |doc| doc.version + 1);
                if let Some(version) =
                    entry.documents.update(snapshot.uri, next_version, snapshot.text)
                {
                    process.notify(
                        "textDocument/didChange",
                        json!({
                            "textDocument": { "uri": snapshot.uri, "version": version },
                            "contentChanges": [{ "text": snapshot.text }],
                        }),
                    );
                }
            }
            match process.request(method, params) {
                Ok(request) => request,
                Err(error) => return Some(Err(error)),
            }
        };
        Some(request.wait(timeout))
    }

    /// Files Tempest changed on disk in a workspace, for its servers: each
    /// hears of those its registered watchers cover, and the server of
    /// `language_id`, which asked for the change, of all of them if it
    /// registered none. Paths are absolute.
    pub fn files_changed(
        &self,
        workspace_path: &str,
        language_id: &str,
        changes: &[(String, FileChange)],
    ) {
        if changes.is_empty() {
            return;
        }
        let asker = self.recipe(language_id).map(|recipe| entry_id(workspace_path, recipe));
        let servers = self.inner.servers.lock().unwrap();
        for (id, entry) in servers.iter() {
            if entry.workspace_path != workspace_path
                || !matches!(entry.status, Status::Ready | Status::Indexing)
            {
                continue;
            }
            if let Some(process) = &entry.process {
                process.files_changed(changes, asker.as_deref() == Some(id.as_str()));
            }
        }
    }

    /// What a server has logged, or why it failed before it could log.
    pub fn log(&self, id: &str) -> Vec<String> {
        let servers = self.inner.servers.lock().unwrap();
        match servers.get(id) {
            Some(Entry { process: Some(process), .. }) => process.log_lines(),
            Some(entry) => entry.last_error.clone().into_iter().collect(),
            None => Vec::new(),
        }
    }

    /// The process ids of running local servers, for the local memory sampler.
    /// Remote SSH host servers are excluded here so their PIDs are never
    /// queried on the local Mac; use [`Self::sample_memory_matching`] to
    /// sample both local and remote servers safely.
    pub fn live_pids(&self) -> Vec<(String, u32)> {
        let servers = self.inner.servers.lock().unwrap();
        servers
            .iter()
            .filter(|(_, entry)| crate::parse_host_path(&entry.workspace_path).is_none())
            .filter_map(|(id, entry)| Some((id.clone(), entry.process.as_ref()?.pid()?)))
            .collect()
    }

    /// Running remote servers' process ids, grouped by host machine name.
    pub fn live_remote_pids(&self) -> BTreeMap<String, Vec<(String, u32)>> {
        let servers = self.inner.servers.lock().unwrap();
        let mut by_machine: BTreeMap<String, Vec<(String, u32)>> = BTreeMap::new();
        for (id, entry) in servers.iter() {
            let Some((machine, _)) = crate::parse_host_path(&entry.workspace_path) else {
                continue;
            };
            if let Some(pid) = entry.process.as_ref().and_then(ServerProcess::pid) {
                by_machine.entry(machine.to_owned()).or_default().push((id.clone(), pid));
            }
        }
        by_machine
    }

    /// Sample resident memory for all running servers whose id is in `wanted`,
    /// querying local `ps` for local servers and each SSH host's `ps` for
    /// remote servers.
    pub fn sample_memory_matching(&self, wanted: &HashSet<String>) -> Vec<Sample> {
        if wanted.is_empty() {
            return Vec::new();
        }
        let local: Vec<(String, u32)> =
            self.live_pids().into_iter().filter(|(id, _)| wanted.contains(id)).collect();
        let mut samples = memory::sample_pids(&local);
        let remote_groups = self.live_remote_pids();
        if !remote_groups.is_empty() {
            // Clone the Arc in its own statement so the RwLockReadGuard is
            // dropped before making any blocking remote `ps` RPCs.
            let remote = self.inner.remote.read().clone();
            if let Some(remote) = remote {
                for (machine, pids) in remote_groups {
                    let matching: Vec<(String, u32)> =
                        pids.into_iter().filter(|(id, _)| wanted.contains(id)).collect();
                    if !matching.is_empty() {
                        samples.extend(remote.sample_memory(&machine, &matching));
                    }
                }
            }
        }
        samples
    }

    fn remove(&self, ids: Vec<String>) {
        for id in ids {
            let Some(mut entry) = self.inner.servers.lock().unwrap().remove(&id) else {
                continue;
            };
            if let Some(process) = entry.process.take() {
                process.stop();
            }
            // Its diagnostics describe nothing any more.
            for document in entry.documents.all() {
                self.inner.events.diagnostics(
                    id.clone(),
                    document.uri.clone(),
                    None,
                    Value::Array(Vec::new()),
                );
            }
            entry.status = Status::Stopped;
            self.inner.announce(state_of(&id, &entry));
        }
    }

    /// Stop one server and forget it.
    pub fn stop(&self, id: &str) {
        self.remove(vec![id.to_owned()]);
    }

    /// Stop every server of a workspace, when it closes.
    pub fn stop_workspace(&self, workspace_path: &str) {
        let ids = self
            .inner
            .servers
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, entry)| entry.workspace_path == workspace_path)
            .map(|(id, _)| id.clone())
            .collect();
        self.remove(ids);
    }

    /// Stop every server running on SSH host `machine`, when the host is removed.
    pub fn stop_machine(&self, machine: &str) {
        let ids = self
            .inner
            .servers
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, entry)| {
                crate::parse_host_path(&entry.workspace_path)
                    .is_some_and(|(host, _)| host == machine)
            })
            .map(|(id, _)| id.clone())
            .collect();
        self.remove(ids);
    }

    /// Recover remote SSH host servers that entered `Status::Error` (for
    /// example while `herdr-core` was disconnected): entries that still have
    /// open documents are restarted so open tabs come back online, and entries
    /// with no open documents are removed so the next `did_open` starts fresh.
    pub fn restart_errored_remote(&self) {
        let (to_restart, to_remove): (Vec<String>, Vec<String>) = {
            let servers = self.inner.servers.lock().unwrap();
            let mut restart = Vec::new();
            let mut remove = Vec::new();
            for (id, entry) in servers.iter() {
                if crate::parse_host_path(&entry.workspace_path).is_none()
                    || entry.status != Status::Error
                {
                    continue;
                }
                if entry.documents.is_empty() {
                    remove.push(id.clone());
                } else {
                    restart.push(id.clone());
                }
            }
            (restart, remove)
        };
        if !to_remove.is_empty() {
            self.remove(to_remove);
        }
        for id in to_restart {
            self.restart(&id);
        }
    }

    pub fn stop_all(&self) {
        let ids = self.inner.servers.lock().unwrap().keys().cloned().collect();
        self.remove(ids);
    }

    /// Stop every server and return when they are gone, for quitting:
    /// they are children of this process and must not outlive it. Each is
    /// given two seconds; they go at the same time.
    pub fn stop_all_and_wait(&self) {
        let entries: Vec<Entry> =
            std::mem::take(&mut *self.inner.servers.lock().unwrap()).into_values().collect();
        let stopping: Vec<_> = entries
            .into_iter()
            .filter_map(|mut entry| entry.process.take())
            .map(|process| std::thread::spawn(move || process.stop_and_wait()))
            .collect();
        for thread in stopping {
            let _ = thread.join();
        }
    }

    /// Stop a server and start it afresh, replaying its open documents.
    pub fn restart(&self, id: &str) {
        let (old, generation, state) = {
            let mut servers = self.inner.servers.lock().unwrap();
            let Some(entry) = servers.get_mut(id) else {
                return;
            };
            entry.generation = next_generation();
            entry.restart_count += 1;
            entry.last_error = None;
            entry.status = first_status(&entry.workspace_path, entry.recipe);
            (entry.process.take(), entry.generation, state_of(id, entry))
        };
        if let Some(process) = old {
            process.stop();
        }
        self.inner.announce(state);
        self.begin(id.to_owned(), generation);
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;

    use super::*;

    static RECIPES: [Recipe; 1] = [Recipe {
        name: "fake-ls",
        language_ids: &["fake"],
        installer: Spec::System { binary: "fake-ls" },
        args: &[],
    }];

    struct Quiet;

    impl RegistryEvents for Quiet {
        fn state(&self, _state: ServerState) {}
        fn diagnostics(&self, _id: String, _uri: String, _version: Option<i64>, _list: Value) {}
    }

    /// A registry whose "fake-ls" is the Python stand-in in `tests/`.
    /// `None` without `python3`.
    fn registry(dir: &Path) -> Option<Registry> {
        let python = std::process::Command::new("python3").arg("--version").output().ok()?;
        if !python.status.success() {
            return None;
        }
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake_server.py");
        let launcher = bin.join("fake-ls");
        std::fs::write(&launcher, format!("#!/bin/sh\nexec python3 '{script}' \"$@\"\n")).unwrap();
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();
        let search_path =
            format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
        let installer = Installer::new(dir.join("lsp"), search_path.clone());
        Some(Registry::new(&RECIPES, installer, search_path, Box::new(Quiet)))
    }

    #[test]
    fn one_hop_queries_say_why_they_cannot_answer_and_find_references() {
        const WS: &str = "/ws/app";
        const URI: &str = "file:///ws/app/a.fake";
        let dir = tempfile::tempdir().unwrap();
        let Some(registry) = registry(dir.path()) else {
            eprintln!("skipped: python3 is not installed");
            return;
        };
        let timeout = Duration::from_secs(10);
        let not_ready = registry.references_at(WS, "fake", URI, 0, 0, timeout).unwrap_err();
        assert!(not_ready.contains("no language server is ready"), "{not_ready}");

        assert!(registry.did_open(WS, URI, "fake", 1, "parse\nuse parse\nother parse"));
        let deadline = Instant::now() + timeout;
        while registry.ready_process(WS, "fake").is_none() {
            assert!(Instant::now() < deadline, "the stand-in server never got ready");
            std::thread::sleep(Duration::from_millis(10));
        }

        let found = registry.references_at(WS, "fake", URI, 0, 2, timeout).unwrap();
        let lines: Vec<u64> = found.iter().map(|place| place.start.line).collect();
        assert_eq!(lines, [0, 1, 2]);
        assert!(found.iter().all(|place| place.uri == URI));

        // The stand-in has no call hierarchy, and says so by leaving it out.
        let refused = registry.incoming_calls_at(WS, "fake", URI, 0, 2, timeout).unwrap_err();
        assert!(refused.contains("does not offer"), "{refused}");
        registry.stop_all_and_wait();
    }
}
