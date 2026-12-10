//! Claude Cloud & Managed Agents view: lists remote sessions across both
//! Anthropic planes (Claude Code Cloud / `claude.ai/code` and Managed Agents),
//! creates new sessions, follows live transcripts (SSE streaming for Managed
//! Agents and polling for Claude Code Cloud), sends follow-up messages,
//! approves or denies pending tool calls, interrupts, archives, opens web
//! sessions in a Tempest browser tab, or teleports them into a local terminal.
//!
//! All network and credential operations run off the main thread (CLAUDE.md
//! rule 1).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::StreamExt as _;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit::component::menu::{DropdownMenu, PopupMenu, PopupMenuItem};
use gpui_kit::component::{Disableable, Icon, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, AnyWindowHandle, Context, Entity, EventEmitter, Hsla, ScrollHandle, SharedString,
    Task, Window, div, px,
};
use tempest_claude_cloud::{
    CloudAuthStatus, CloudClient, CloudEnvironment, CloudSession, CreateCloudSessionRequest,
    CreateManagedSessionRequest, ManagedAgentDef, ManagedRepoMount, SessionEvent, SessionEventKind,
    SessionSource, SessionStatus, pending_tool_approvals,
};
use tempest_core::file_links::{ChatLink, FileRef, linkify_markdown, parse_markdown_link};
use tempest_ui::theme;
use tempest_ui::widgets::interactive_chat_text;

/// How often an actively followed Claude Code Cloud session refreshes events.
const CLOUD_POLL_INTERVAL: Duration = Duration::from_secs(4);

/// Default context from the active Tempest worktree to prefill New Session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorktreeDefaults {
    pub repo_url: Option<String>,
    pub branch: Option<String>,
}

pub enum ClaudeCloudEvent {
    /// Open `https://claude.ai/code/<id>` or a clicked web link in a Tempest browser tab.
    OpenInBrowser(String),
    /// Open `https://claude.ai/code/<id>` or a clicked web link in the system default browser (⌘-click).
    OpenExternally(String),
    /// Open a file link or file path clicked in a cloud session transcript.
    OpenFile {
        file: FileRef,
        repo_url: Option<String>,
        branch: Option<String>,
        mount_path: Option<String>,
        builtin_only: bool,
    },
    /// Launch a local Claude tab running `claude --teleport <session_id>`.
    Teleport { session_id: String, title: String, repo_url: Option<String>, branch: Option<String> },
    /// Launch a local terminal running `ant beta:sessions connect <session_id>`.
    ConnectTerminal { session_id: String, title: String },
    /// List a Claude Code Cloud session in the sidebar, as a worktree.
    ShowInSidebar(Box<CloudSession>),
    /// Open Settings → Claude Cloud.
    OpenSettings,
    /// Close the overlay.
    Close,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceFilter {
    All,
    ClaudeCodeCloud,
    ManagedAgent,
}

impl SourceFilter {
    fn to_option(self) -> Option<SessionSource> {
        match self {
            SourceFilter::All => None,
            SourceFilter::ClaudeCodeCloud => Some(SessionSource::ClaudeCodeCloud),
            SourceFilter::ManagedAgent => Some(SessionSource::ManagedAgent),
        }
    }
}

struct CreateForm {
    source: SessionSource,
    title: Entity<InputState>,
    prompt: Entity<TextareaState>,
    repo_url: Entity<InputState>,
    branch: Entity<InputState>,
    repo_token: Entity<InputState>,
    model: Entity<InputState>,
    mount_path: Entity<InputState>,
    selected_agent_id: Option<String>,
    selected_env_id: Option<String>,
    error: Option<String>,
}

pub struct ClaudeCloudView {
    client: CloudClient,
    allow_keychain: bool,
    defaults: WorktreeDefaults,
    auth: CloudAuthStatus,
    filter: SourceFilter,
    show_archived: bool,
    sessions: Vec<CloudSession>,
    warnings: Vec<String>,
    agents: Vec<ManagedAgentDef>,
    cloud_envs: Vec<CloudEnvironment>,
    managed_envs: Vec<CloudEnvironment>,
    selected_id: Option<String>,
    selected_source: Option<SessionSource>,
    events: Vec<SessionEvent>,
    loading_sessions: bool,
    loading_events: bool,
    busy: bool,
    following: bool,
    follow_stop: Option<Arc<AtomicBool>>,
    _follow_task: Option<Task<()>>,
    status_message: Option<String>,
    error: Option<String>,
    refresh_gen: u64,
    events_gen: u64,
    /// Per-session message drafts keyed by `(source, session_id)` so a draft
    /// typed for one session never leaks into another session when selection changes.
    composers: HashMap<(SessionSource, String), Entity<TextareaState>>,
    /// Initial drafts to seed into a session's composer when it is next created
    /// (for example, restoring an initial prompt after Managed session creation
    /// succeeded but sending the prompt failed).
    pending_drafts: HashMap<(SessionSource, String), String>,
    /// Remembered repository mount paths per session id (preserving custom
    /// `mount_path` values entered during Managed Agents creation even if a
    /// subsequent session-list response omits `resources[].mount_path`).
    session_mounts: HashMap<String, String>,
    create_form: Option<CreateForm>,
    /// Cached linkified Markdown per event index `(raw_text, linkified_markdown)`
    /// so typing in the composer never re-parses unchanged transcript messages.
    linkified_cache: RefCell<HashMap<usize, (String, SharedString)>>,
    sessions_scroll: ScrollHandle,
    events_scroll: ScrollHandle,
    form_scroll: ScrollHandle,
}

impl EventEmitter<ClaudeCloudEvent> for ClaudeCloudView {}

impl Drop for ClaudeCloudView {
    fn drop(&mut self) {
        if let Some(stop) = self.follow_stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
    }
}

impl ClaudeCloudView {
    pub fn new(
        client: CloudClient,
        allow_keychain: bool,
        defaults: WorktreeDefaults,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self {
            client,
            allow_keychain,
            defaults,
            auth: CloudAuthStatus::default(),
            filter: SourceFilter::All,
            show_archived: false,
            sessions: Vec::new(),
            warnings: Vec::new(),
            agents: Vec::new(),
            cloud_envs: Vec::new(),
            managed_envs: Vec::new(),
            selected_id: None,
            selected_source: None,
            events: Vec::new(),
            loading_sessions: false,
            loading_events: false,
            busy: false,
            following: false,
            follow_stop: None,
            _follow_task: None,
            status_message: None,
            error: None,
            refresh_gen: 0,
            events_gen: 0,
            composers: HashMap::new(),
            pending_drafts: HashMap::new(),
            session_mounts: HashMap::new(),
            create_form: None,
            linkified_cache: RefCell::new(HashMap::new()),
            sessions_scroll: ScrollHandle::new(),
            events_scroll: ScrollHandle::new(),
            form_scroll: ScrollHandle::new(),
        };
        if allow_keychain || !view.client.is_system_default() {
            view.refresh(cx);
        }
        view
    }

    pub fn set_defaults(&mut self, defaults: WorktreeDefaults) {
        self.defaults = defaults;
    }

    pub fn sessions(&self) -> &[CloudSession] {
        &self.sessions
    }

    pub fn events(&self) -> &[SessionEvent] {
        &self.events
    }

    pub fn auth(&self) -> &CloudAuthStatus {
        &self.auth
    }

    pub fn is_loading(&self) -> bool {
        self.loading_sessions || self.loading_events || self.busy
    }

    pub fn is_following(&self) -> bool {
        self.following
    }

    pub fn selected_session(&self) -> Option<&CloudSession> {
        let id = self.selected_id.as_deref()?;
        let source = self.selected_source?;
        self.sessions.iter().find(|s| s.source == source && s.id == id)
    }

    fn is_selected(&self, source: SessionSource, id: &str) -> bool {
        self.selected_source == Some(source) && self.selected_id.as_deref() == Some(id)
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn status_message(&self) -> Option<&str> {
        self.status_message.as_deref()
    }

    pub fn set_filter(&mut self, filter: SourceFilter, cx: &mut Context<Self>) {
        if self.filter == filter {
            return;
        }
        self.filter = filter;
        self.refresh(cx);
    }

    pub fn toggle_archived(&mut self, cx: &mut Context<Self>) {
        self.show_archived = !self.show_archived;
        self.refresh(cx);
    }

    /// Reload auth status, sessions, agents, and environments off the main thread.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.refresh_gen = self.refresh_gen.wrapping_add(1);
        let generation = self.refresh_gen;
        self.loading_sessions = true;
        self.error = None;
        let client = self.client.clone();
        let allow_keychain = self.allow_keychain;
        let source = self.filter.to_option();
        let include_archived = self.show_archived;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_executor()
                .spawn(async move {
                    let auth = client.auth_status(allow_keychain);
                    let mut listed = client.list_sessions(source, include_archived, allow_keychain);
                    let agents = if auth.managed_agents_connected {
                        match client.list_managed_agents_with(allow_keychain) {
                            Ok(list) => list,
                            Err(err) => {
                                listed.warnings.push(format!("Managed Agents list: {err}"));
                                Vec::new()
                            }
                        }
                    } else {
                        Vec::new()
                    };
                    let cloud_envs = if auth.claude_code_connected {
                        match client
                            .list_environments(SessionSource::ClaudeCodeCloud, allow_keychain)
                        {
                            Ok(list) => list,
                            Err(err) => {
                                listed
                                    .warnings
                                    .push(format!("Claude Code Cloud environments: {err}"));
                                Vec::new()
                            }
                        }
                    } else {
                        Vec::new()
                    };
                    let managed_envs = if auth.managed_agents_connected {
                        match client.list_environments(SessionSource::ManagedAgent, allow_keychain)
                        {
                            Ok(list) => list,
                            Err(err) => {
                                listed.warnings.push(format!("Managed Agents environments: {err}"));
                                Vec::new()
                            }
                        }
                    } else {
                        Vec::new()
                    };
                    (auth, listed, agents, cloud_envs, managed_envs)
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                if this.refresh_gen != generation {
                    return;
                }
                let (auth, listed, agents, cloud_envs, managed_envs) = loaded;
                this.auth = auth;
                this.sessions = listed.sessions;
                this.warnings = listed.warnings;
                this.agents = agents;
                this.cloud_envs = cloud_envs;
                this.managed_envs = managed_envs;
                this.loading_sessions = false;

                // Keep existing selection if still present (matching both source
                // and id); otherwise auto-select the newest. Never discard an open
                // New Session draft when a delayed refresh finishes.
                let still_exists = match (this.selected_source, this.selected_id.as_deref()) {
                    (Some(src), Some(id)) => {
                        this.sessions.iter().any(|s| s.source == src && s.id == id)
                    }
                    _ => false,
                };
                if let Some(form) = &mut this.create_form {
                    if form.selected_agent_id.is_none() {
                        form.selected_agent_id = this.agents.first().map(|a| a.id.clone());
                    }
                    if form.selected_env_id.is_none() {
                        form.selected_env_id = match form.source {
                            SessionSource::ClaudeCodeCloud => {
                                this.cloud_envs.first().map(|e| e.id.clone())
                            }
                            SessionSource::ManagedAgent => {
                                this.managed_envs.first().map(|e| e.id.clone())
                            }
                        };
                    }
                    if !still_exists {
                        this.stop_following();
                        if let Some(first) = this.sessions.first() {
                            this.selected_id = Some(first.id.clone());
                            this.selected_source = Some(first.source);
                        } else {
                            this.selected_id = None;
                            this.selected_source = None;
                        }
                        this.events.clear();
                    }
                } else if !still_exists {
                    this.stop_following();
                    if let Some(first) = this.sessions.first().cloned() {
                        this.select_session(first.id, first.source, cx);
                    } else {
                        this.selected_id = None;
                        this.selected_source = None;
                        this.events.clear();
                    }
                } else if let (Some(id), Some(src)) =
                    (this.selected_id.clone(), this.selected_source)
                {
                    this.load_events(id, src, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn select_session(&mut self, id: String, source: SessionSource, cx: &mut Context<Self>) {
        self.create_form = None;
        self.error = None;
        self.status_message = None;
        self.stop_following();
        self.selected_id = Some(id.clone());
        self.selected_source = Some(source);
        self.events.clear();
        let should_follow = self
            .sessions
            .iter()
            .find(|s| s.source == source && s.id == id)
            .is_some_and(|s| s.status.is_active());
        if source == SessionSource::ManagedAgent && should_follow {
            // Open the live SSE subscription first; once connected, start_following
            // triggers load_events so no events can fall in the gap between the
            // history snapshot and stream establishment.
            self.loading_events = true;
            self.start_following(id, source, cx);
        } else {
            self.load_events(id.clone(), source, cx);
            if should_follow {
                self.start_following(id, source, cx);
            }
        }
        cx.notify();
    }

    fn load_events(&mut self, id: String, source: SessionSource, cx: &mut Context<Self>) {
        self.events_gen = self.events_gen.wrapping_add(1);
        let generation = self.events_gen;
        self.loading_events = true;
        let client = self.client.clone();
        let allow_keychain = self.allow_keychain;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    // Fetch events BEFORE session metadata so `sess` is at least
                    // as fresh as `evs`, and any status event emitted afterwards
                    // on SSE will be present in `extra_streamed`.
                    let evs = client.list_events(source, &id, allow_keychain);
                    let sess = client.get_session(source, &id, allow_keychain).ok();
                    (id, sess, evs)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let (id, sess, evs) = res;
                if this.events_gen != generation || !this.is_selected(source, &id) {
                    return;
                }
                this.loading_events = false;
                if let Some(updated) = sess
                    && let Some(slot) =
                        this.sessions.iter_mut().find(|s| s.source == source && s.id == id)
                {
                    *slot = updated;
                }
                match evs {
                    Ok(events) => {
                        let incoming_ids: HashSet<String> = events
                            .iter()
                            .filter(|e| !e.id.is_empty())
                            .map(|e| e.id.clone())
                            .collect();
                        let extra_streamed: Vec<SessionEvent> = this
                            .events
                            .iter()
                            .filter(|e| !e.id.is_empty() && !incoming_ids.contains(&e.id))
                            .cloned()
                            .collect();
                        let latest_streamed_status =
                            extra_streamed.iter().rev().find_map(status_from_event);
                        let mut merged = events;
                        merged.extend(extra_streamed);
                        this.events = merged;
                        if let Some(status) = latest_streamed_status
                            && let Some(slot) =
                                this.sessions.iter_mut().find(|s| s.source == source && s.id == id)
                        {
                            slot.status = status;
                        }
                    }
                    Err(err) => this.error = Some(err.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn toggle_following(&mut self, cx: &mut Context<Self>) {
        if self.following {
            self.stop_following();
            cx.notify();
        } else if let (Some(id), Some(source)) = (self.selected_id.clone(), self.selected_source) {
            self.error = None;
            if source == SessionSource::ClaudeCodeCloud {
                self.load_events(id.clone(), source, cx);
            }
            // For ManagedAgent, start_following loads history strictly after SSE opens.
            self.start_following(id, source, cx);
            cx.notify();
        }
    }

    fn stop_following(&mut self) {
        self.following = false;
        if let Some(stop) = self.follow_stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
        self._follow_task = None;
    }

    fn start_following(&mut self, id: String, source: SessionSource, cx: &mut Context<Self>) {
        self.stop_following();
        let stop = Arc::new(AtomicBool::new(false));
        self.follow_stop = Some(stop.clone());
        self.following = true;
        let client = self.client.clone();
        let allow_keychain = self.allow_keychain;

        let task = match source {
            SessionSource::ManagedAgent => cx.spawn(async move |this, cx| {
                enum StreamMsg {
                    Connected,
                    Event(SessionEvent),
                    Error(String),
                }
                // Reconnect automatically when a live server/proxy closes an
                // active SSE stream cleanly (EOF), up to a bounded retry count
                // so middlebox idle timeouts do not silently drop live updates.
                // Non-live fake transports finish deterministically on EOF.
                let mut eof_retries: u8 = 0;
                const MAX_EOF_RETRIES: u8 = 3;
                loop {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let (tx, mut rx) = futures::channel::mpsc::unbounded::<StreamMsg>();
                    let stream_stop = stop.clone();
                    let stream_client = client.clone();
                    let stream_id = id.clone();
                    let handle = std::thread::spawn(move || {
                        let open_tx = tx.clone();
                        let ev_tx = tx.clone();
                        let res = stream_client.stream_managed_events_with_open(
                            &stream_id,
                            allow_keychain,
                            &stream_stop,
                            move || {
                                let _ = open_tx.unbounded_send(StreamMsg::Connected);
                            },
                            move |ev| {
                                let _ = ev_tx.unbounded_send(StreamMsg::Event(ev));
                            },
                        );
                        if let Err(err) = res
                            && !stream_stop.load(Ordering::Relaxed)
                        {
                            let _ = tx.unbounded_send(StreamMsg::Error(err.to_string()));
                        }
                    });

                    let mut saw_error = false;
                    let mut saw_event = false;
                    while let Some(msg) = rx.next().await {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let stop_ref = stop.clone();
                        let is_err = matches!(msg, StreamMsg::Error(_));
                        if matches!(msg, StreamMsg::Event(_)) {
                            saw_event = true;
                        }
                        if is_err {
                            saw_error = true;
                        }
                        let ok = this.update(cx, |this, cx| {
                            if !this.is_selected(SessionSource::ManagedAgent, &id) {
                                return;
                            }
                            match msg {
                                StreamMsg::Connected => {
                                    this.load_events(id.clone(), SessionSource::ManagedAgent, cx);
                                }
                                StreamMsg::Event(ev) => {
                                    if let Some(status) = status_from_event(&ev) {
                                        if let Some(slot) = this.sessions.iter_mut().find(|s| {
                                            s.source == SessionSource::ManagedAgent && s.id == id
                                        }) {
                                            slot.status = status;
                                        }
                                        if status.is_terminal() {
                                            this.following = false;
                                            stop_ref.store(true, Ordering::Relaxed);
                                        }
                                    }
                                    if ev.id.is_empty()
                                        || !this.events.iter().any(|e| e.id == ev.id)
                                    {
                                        this.events.push(ev);
                                    }
                                    cx.notify();
                                }
                                StreamMsg::Error(err) => {
                                    this.loading_events = false;
                                    this.following = false;
                                    this.error = Some(format!("Live stream stopped: {err}"));
                                    cx.notify();
                                }
                            }
                        });
                        if ok.is_err() || is_err {
                            break;
                        }
                    }
                    let _ = handle.join();
                    if saw_error || stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let still_active = this
                        .update(cx, |this, _| {
                            this.is_selected(SessionSource::ManagedAgent, &id)
                                && this.selected_session().is_some_and(|s| !s.status.is_terminal())
                        })
                        .unwrap_or(false);
                    if !still_active {
                        break;
                    }
                    if allow_keychain && eof_retries < MAX_EOF_RETRIES {
                        eof_retries = if saw_event { 1 } else { eof_retries + 1 };
                        cx.background_executor().timer(Duration::from_secs(2)).await;
                        continue;
                    }
                    let _ = this.update(cx, |this, cx| {
                        if this.is_selected(SessionSource::ManagedAgent, &id) {
                            this.following = false;
                            this.status_message = Some(
                                "Live stream closed by server. Click Follow Live to reconnect."
                                    .into(),
                            );
                            cx.notify();
                        }
                    });
                    break;
                }
                let _ = this.update(cx, |this, cx| {
                    if this.is_selected(SessionSource::ManagedAgent, &id) {
                        this.following = false;
                        cx.notify();
                    }
                });
                stop.store(true, Ordering::Relaxed);
            }),
            SessionSource::ClaudeCodeCloud => cx.spawn(async move |this, cx| {
                while !stop.load(Ordering::Relaxed) {
                    cx.background_executor().timer(CLOUD_POLL_INTERVAL).await;
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let poll_client = client.clone();
                    let poll_id = id.clone();
                    let fetched = cx
                        .background_executor()
                        .spawn(async move {
                            let sess = poll_client.get_session(
                                SessionSource::ClaudeCodeCloud,
                                &poll_id,
                                allow_keychain,
                            )?;
                            let evs = poll_client.list_events(
                                SessionSource::ClaudeCodeCloud,
                                &poll_id,
                                allow_keychain,
                            )?;
                            Ok::<_, tempest_claude_cloud::Error>((sess, evs))
                        })
                        .await;
                    let keep_going = this
                        .update(cx, |this, cx| {
                            if !this.is_selected(SessionSource::ClaudeCodeCloud, &id)
                                || !this.following
                            {
                                return false;
                            }
                            match fetched {
                                Ok((updated, events)) => {
                                    let terminal = updated.status.is_terminal();
                                    if let Some(slot) = this.sessions.iter_mut().find(|s| {
                                        s.source == SessionSource::ClaudeCodeCloud && s.id == id
                                    }) {
                                        *slot = updated;
                                    }
                                    this.events = events;
                                    if terminal {
                                        this.following = false;
                                    }
                                    cx.notify();
                                    !terminal
                                }
                                Err(err) => {
                                    this.following = false;
                                    this.error = Some(format!("Live polling stopped: {err}"));
                                    cx.notify();
                                    false
                                }
                            }
                        })
                        .unwrap_or(false);
                    if !keep_going {
                        break;
                    }
                }
            }),
        };
        self._follow_task = Some(task);
    }

    pub fn open_create_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Never overwrite an already-open New Session draft.
        if self.create_form.is_some() {
            return;
        }
        let default_source = if self.filter == SourceFilter::ManagedAgent
            || (!self.auth.claude_code_connected && self.auth.managed_agents_connected)
        {
            SessionSource::ManagedAgent
        } else {
            SessionSource::ClaudeCodeCloud
        };
        let repo_default = self.defaults.repo_url.clone().unwrap_or_default();
        let branch_default = self.defaults.branch.clone().unwrap_or_default();
        let selected_agent_id = self.agents.first().map(|a| a.id.clone());
        let selected_env_id = match default_source {
            SessionSource::ClaudeCodeCloud => self.cloud_envs.first().map(|e| e.id.clone()),
            SessionSource::ManagedAgent => self.managed_envs.first().map(|e| e.id.clone()),
        };
        self.create_form = Some(CreateForm {
            source: default_source,
            title: cx.new(|cx| InputState::new(window, cx).placeholder("Optional session title")),
            prompt: cx.new(|cx| {
                TextareaState::new(window, cx)
                    .placeholder("Describe the task for Claude to work on…")
            }),
            repo_url: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("https://github.com/owner/repo")
                    .default_value(repo_default)
            }),
            branch: cx.new(|cx| {
                InputState::new(window, cx).placeholder("main").default_value(branch_default)
            }),
            repo_token: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("Optional GitHub token (private repos / push)")
                    .masked(true)
            }),
            model: cx.new(|cx| {
                InputState::new(window, cx).placeholder("Optional model (e.g. claude-opus-4-6)")
            }),
            mount_path: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("/workspace/repo")
                    .default_value("/workspace/repo")
            }),
            selected_agent_id,
            selected_env_id,
            error: None,
        });
        cx.notify();
    }

    pub fn close_create_form(&mut self, cx: &mut Context<Self>) {
        self.create_form = None;
        if let (Some(id), Some(source)) = (self.selected_id.clone(), self.selected_source)
            && self.events.is_empty()
            && !self.loading_events
        {
            self.select_session(id, source, cx);
            return;
        }
        cx.notify();
    }

    pub fn set_create_source(&mut self, source: SessionSource, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.create_form {
            form.source = source;
            form.error = None;
            form.selected_env_id = match source {
                SessionSource::ClaudeCodeCloud => self.cloud_envs.first().map(|e| e.id.clone()),
                SessionSource::ManagedAgent => self.managed_envs.first().map(|e| e.id.clone()),
            };
            if source == SessionSource::ManagedAgent && form.selected_agent_id.is_none() {
                form.selected_agent_id = self.agents.first().map(|a| a.id.clone());
            }
            cx.notify();
        }
    }

    /// Submit the open New Session form off the main thread.
    pub fn submit_create(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let Some(form) = &self.create_form else {
            return;
        };
        let source = form.source;
        let title = non_empty(form.title.read(cx).value().as_str());
        let prompt = form.prompt.read(cx).value().trim().to_owned();
        let repo_url = non_empty(form.repo_url.read(cx).value().as_str());
        let branch = non_empty(form.branch.read(cx).value().as_str());
        let repo_token = non_empty(form.repo_token.read(cx).value().as_str());
        let model = non_empty(form.model.read(cx).value().as_str());
        let mount_path = non_empty(form.mount_path.read(cx).value().as_str())
            .unwrap_or_else(|| "/workspace/repo".to_owned());
        let agent_id = form.selected_agent_id.clone();
        let env_id = form.selected_env_id.clone();

        match source {
            SessionSource::ClaudeCodeCloud => {
                if prompt.is_empty() {
                    if let Some(f) = &mut self.create_form {
                        f.error =
                            Some("Enter a prompt to start a Claude Code Cloud session.".into());
                    }
                    cx.notify();
                    return;
                }
                let req = CreateCloudSessionRequest {
                    prompt,
                    title,
                    environment_id: env_id,
                    repo_url,
                    branch,
                    model,
                };
                self.create_cloud_session(req, cx);
            }
            SessionSource::ManagedAgent => {
                let Some(agent_id) = agent_id else {
                    if let Some(f) = &mut self.create_form {
                        f.error = Some("Select a Managed Agent first.".into());
                    }
                    cx.notify();
                    return;
                };
                let Some(environment_id) = env_id else {
                    if let Some(f) = &mut self.create_form {
                        f.error = Some("Select a Managed Agents environment first.".into());
                    }
                    cx.notify();
                    return;
                };
                let repo = repo_url.map(|url| ManagedRepoMount {
                    url,
                    branch,
                    mount_path,
                    authorization_token: repo_token,
                });
                let req = CreateManagedSessionRequest {
                    agent_id,
                    environment_id,
                    title,
                    prompt: non_empty(&prompt),
                    model,
                    repo,
                };
                self.create_managed_session(req, cx);
            }
        }
    }

    pub fn create_cloud_session(&mut self, req: CreateCloudSessionRequest, cx: &mut Context<Self>) {
        self.busy = true;
        self.error = None;
        let client = self.client.clone();
        let allow_keychain = self.allow_keychain;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.create_cloud_session(&req, allow_keychain) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match res {
                    Ok(session) => {
                        let id = session.id.clone();
                        this.refresh_gen = this.refresh_gen.wrapping_add(1);
                        let widened_filter = this
                            .filter
                            .to_option()
                            .is_some_and(|f| f != SessionSource::ClaudeCodeCloud);
                        if widened_filter {
                            this.filter = SourceFilter::All;
                        }
                        this.create_form = None;
                        this.sessions.insert(0, session);
                        this.select_session(id.clone(), SessionSource::ClaudeCodeCloud, cx);
                        this.status_message = Some(format!("Created cloud session {id}"));
                        if widened_filter {
                            this.refresh(cx);
                        }
                    }
                    Err(err) => {
                        if let Some(f) = &mut this.create_form {
                            f.error = Some(err.to_string());
                        } else {
                            this.error = Some(err.to_string());
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn create_managed_session(
        &mut self,
        req: CreateManagedSessionRequest,
        cx: &mut Context<Self>,
    ) {
        self.busy = true;
        self.error = None;
        let initial_prompt = req.prompt.clone();
        let requested_mount =
            req.repo.as_ref().map(|r| r.mount_path.trim().to_owned()).filter(|m| !m.is_empty());
        let client = self.client.clone();
        let allow_keychain = self.allow_keychain;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.create_managed_session_with(&req, allow_keychain) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match res {
                    Ok(created) => {
                        let id = created.session.id.clone();
                        if let Some(ref mp) = requested_mount {
                            this.session_mounts.insert(id.clone(), mp.clone());
                        }
                        this.refresh_gen = this.refresh_gen.wrapping_add(1);
                        let widened_filter = this
                            .filter
                            .to_option()
                            .is_some_and(|f| f != SessionSource::ManagedAgent);
                        if widened_filter {
                            this.filter = SourceFilter::All;
                        }
                        this.create_form = None;
                        this.sessions.insert(0, created.session);
                        this.select_session(id.clone(), SessionSource::ManagedAgent, cx);
                        if let Some(prompt_err) = created.prompt_error {
                            // Preserve the unsent initial prompt in the new session's
                            // composer so the user can retry without retyping.
                            if let Some(prompt) = initial_prompt {
                                this.pending_drafts
                                    .insert((SessionSource::ManagedAgent, id.clone()), prompt);
                            }
                            this.error = Some(format!(
                                "Created managed session {id}, but sending the initial prompt failed: {prompt_err}"
                            ));
                        } else {
                            this.status_message = Some(format!("Created managed session {id}"));
                        }
                        if widened_filter {
                            this.refresh(cx);
                        }
                    }
                    Err(err) => {
                        if let Some(f) = &mut this.create_form {
                            f.error = Some(err.to_string());
                        } else {
                            this.error = Some(err.to_string());
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn send_message_text(&mut self, text: String, cx: &mut Context<Self>) {
        self.send_message_inner(text, None, cx);
    }

    fn send_message_inner(
        &mut self,
        text: String,
        clear_composer: Option<(Entity<TextareaState>, AnyWindowHandle)>,
        cx: &mut Context<Self>,
    ) {
        if self.busy {
            return;
        }
        let trimmed = text.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        let (Some(id), Some(source)) = (self.selected_id.clone(), self.selected_source) else {
            return;
        };
        self.busy = true;
        self.error = None;
        let client = self.client.clone();
        let allow_keychain = self.allow_keychain;
        let sent_trimmed = trimmed.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    client.send_message(source, &id, &trimmed, allow_keychain).map(|()| id)
                })
                .await;
            let succeeded = this
                .update(cx, |this, cx| {
                    this.busy = false;
                    let ok = match res {
                        Ok(id) => {
                            this.status_message = Some("Message sent.".into());
                            if this.is_selected(source, &id) {
                                if source == SessionSource::ManagedAgent && !this.following {
                                    this.start_following(id, source, cx);
                                } else {
                                    this.load_events(id.clone(), source, cx);
                                    if !this.following {
                                        this.start_following(id, source, cx);
                                    }
                                }
                            }
                            true
                        }
                        Err(err) => {
                            this.error = Some(err.to_string());
                            false
                        }
                    };
                    cx.notify();
                    ok
                })
                .unwrap_or(false);
            if succeeded && let Some((composer, win_handle)) = clear_composer {
                let _ = win_handle.update(cx, |_, window, cx| {
                    composer.update(cx, |state, cx| {
                        if state.value().trim() == sent_trimmed {
                            state.set_value("", window, cx);
                        }
                    });
                });
            }
        })
        .detach();
    }

    pub fn send_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let (Some(source), Some(id)) = (self.selected_source, self.selected_id.clone()) else {
            return;
        };
        let Some(composer) = self.composers.get(&(source, id)).cloned() else {
            return;
        };
        let text = composer.read(cx).value().to_string();
        if text.trim().is_empty() {
            return;
        }
        // Keep the draft in the textarea until the send succeeds so a failed
        // request never discards the user's message.
        self.send_message_inner(text, Some((composer, window.window_handle())), cx);
    }

    pub fn respond_tool_confirmation(
        &mut self,
        tool_use_id: String,
        allow: bool,
        cx: &mut Context<Self>,
    ) {
        if self.busy {
            return;
        }
        let Some(id) = self.selected_id.clone() else {
            return;
        };
        self.busy = true;
        self.error = None;
        let client = self.client.clone();
        let allow_keychain = self.allow_keychain;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    client
                        .send_tool_confirmation_with(&id, &tool_use_id, allow, None, allow_keychain)
                        .map(|()| id)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match res {
                    Ok(id) => {
                        this.status_message = Some(if allow {
                            "Tool call approved.".into()
                        } else {
                            "Tool call denied.".into()
                        });
                        if this.is_selected(SessionSource::ManagedAgent, &id) {
                            this.load_events(id, SessionSource::ManagedAgent, cx);
                        }
                    }
                    Err(err) => this.error = Some(err.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn interrupt_selected(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let Some(id) = self.selected_id.clone() else {
            return;
        };
        self.busy = true;
        self.error = None;
        let client = self.client.clone();
        let allow_keychain = self.allow_keychain;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    client.interrupt_managed_session_with(&id, allow_keychain).map(|()| id)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match res {
                    Ok(id) => {
                        this.status_message = Some("Sent interrupt.".into());
                        if this.is_selected(SessionSource::ManagedAgent, &id) {
                            this.load_events(id, SessionSource::ManagedAgent, cx);
                        }
                    }
                    Err(err) => this.error = Some(err.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn archive_selected(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let (Some(id), Some(source)) = (self.selected_id.clone(), self.selected_source) else {
            return;
        };
        self.busy = true;
        self.error = None;
        let client = self.client.clone();
        let allow_keychain = self.allow_keychain;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.archive_session(source, &id, allow_keychain) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match res {
                    Ok(archived) => {
                        this.refresh_gen = this.refresh_gen.wrapping_add(1);
                        let was_selected = this.is_selected(archived.source, &archived.id);
                        this.status_message = Some(format!("Archived {}.", archived.id));
                        if this.show_archived {
                            if was_selected {
                                this.stop_following();
                            }
                            if let Some(slot) = this
                                .sessions
                                .iter_mut()
                                .find(|s| s.source == archived.source && s.id == archived.id)
                            {
                                *slot = archived;
                            }
                        } else {
                            this.sessions
                                .retain(|s| !(s.source == archived.source && s.id == archived.id));
                            this.composers.remove(&(archived.source, archived.id.clone()));
                            this.pending_drafts.remove(&(archived.source, archived.id.clone()));
                            if was_selected {
                                this.stop_following();
                                this.selected_id = None;
                                this.selected_source = None;
                                this.events.clear();
                                if let Some(first) = this.sessions.first().cloned() {
                                    this.select_session(first.id, first.source, cx);
                                }
                            }
                        }
                    }
                    Err(err) => this.error = Some(err.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn ensure_composer(
        &mut self,
        source: SessionSource,
        session_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<TextareaState> {
        let key = (source, session_id.to_owned());
        if let Some(existing) = self.composers.get(&key) {
            if let Some(draft) = self.pending_drafts.remove(&key) {
                existing.update(cx, |state, cx| {
                    if state.value().trim().is_empty() {
                        state.set_value(draft, window, cx);
                    }
                });
            }
            return existing.clone();
        }
        let seed = self.pending_drafts.remove(&key).unwrap_or_default();
        let created = cx.new(|cx| {
            let state = TextareaState::new(window, cx)
                .placeholder("Send a follow-up message to this session…");
            if seed.is_empty() { state } else { state.default_value(seed) }
        });
        self.composers.insert(key, created.clone());
        created
    }

    fn render_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let cloud_pill = connection_pill("Claude Code Cloud", self.auth.claude_code_connected);
        let managed_pill = connection_pill("Managed Agents", self.auth.managed_agents_connected);
        let can_create = self.auth.claude_code_connected || self.auth.managed_agents_connected;

        let filter_btn = |id: &'static str, label: &'static str, target: SourceFilter| {
            let active = self.filter == target;
            Button::new(id)
                .xsmall()
                .when(active, Button::primary)
                .when(!active, Button::ghost)
                .label(label)
                .on_click(cx.listener(move |this, _, _, cx| this.set_filter(target, cx)))
        };

        div()
            .flex_none()
            .px_4()
            .py_2p5()
            .border_b_1()
            .border_color(theme::surface0())
            .flex()
            .items_center()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(Icon::new(IconName::Cloud).with_size(px(16.)).text_color(theme::blue()))
                    .child(
                        div()
                            .text_size(px(14.))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme::text())
                            .child("Claude Cloud Sessions"),
                    ),
            )
            .child(cloud_pill)
            .child(managed_pill)
            .child(div().flex_1())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(filter_btn("cloud-filter-all", "All", SourceFilter::All))
                    .child(filter_btn("cloud-filter-ccr", "Cloud", SourceFilter::ClaudeCodeCloud))
                    .child(filter_btn(
                        "cloud-filter-managed",
                        "Managed",
                        SourceFilter::ManagedAgent,
                    )),
            )
            .child(
                Button::new("cloud-toggle-archived")
                    .xsmall()
                    .when(self.show_archived, Button::primary)
                    .when(!self.show_archived, Button::ghost)
                    .label("Archived")
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_archived(cx))),
            )
            .child(
                Button::new("cloud-new-session")
                    .xsmall()
                    .primary()
                    .icon(IconName::Plus)
                    .label("New Session")
                    .disabled(!can_create || self.busy || self.create_form.is_some())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_create_form(window, cx);
                    })),
            )
            .child(
                Button::new("cloud-refresh")
                    .xsmall()
                    .ghost()
                    .icon(IconName::RefreshCw)
                    .tooltip("Refresh (⌘R)")
                    .disabled(self.loading_sessions)
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            )
            .child(
                Button::new("cloud-settings")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Settings)
                    .tooltip("Claude Cloud Settings")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(ClaudeCloudEvent::OpenSettings))),
            )
            .child(
                Button::new("cloud-close")
                    .xsmall()
                    .ghost()
                    .icon(IconName::X)
                    .tooltip("Close")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(ClaudeCloudEvent::Close))),
            )
            .into_any_element()
    }

    fn render_session_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut list = div()
            .id("cloud-sessions-list")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.sessions_scroll)
            .p_2()
            .flex()
            .flex_col()
            .gap_1();

        if self.sessions.is_empty()
            && !self.auth.claude_code_connected
            && !self.auth.managed_agents_connected
            && !self.loading_sessions
        {
            list = list.child(
                div()
                    .p_3()
                    .rounded_md()
                    .bg(theme::mantle())
                    .border_1()
                    .border_color(theme::surface0())
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme::text())
                            .child("Connect Claude Cloud or Managed Agents"),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme::subtext())
                            .child("• Claude Code Cloud: sign in with `claude` CLI (OAuth credentials are detected automatically)."),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme::subtext())
                            .child("• Managed Agents: add an Anthropic API key in Settings → Claude Cloud or set ANTHROPIC_API_KEY."),
                    )
                    .child(
                        Button::new("cloud-empty-settings")
                            .xsmall()
                            .primary()
                            .label("Open Claude Cloud Settings")
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.emit(ClaudeCloudEvent::OpenSettings);
                            })),
                    ),
            );
        } else if self.sessions.is_empty() {
            list = list.child(div().p_4().text_size(px(12.)).text_color(theme::overlay()).child(
                if self.loading_sessions {
                    "Loading remote sessions…"
                } else {
                    "No cloud or managed sessions found."
                },
            ));
        } else {
            for session in &self.sessions {
                let selected =
                    self.is_selected(session.source, &session.id) && self.create_form.is_none();
                let id = session.id.clone();
                let source = session.source;
                let dot_color = status_color(session.status);
                let subtitle = session
                    .repo_url
                    .as_deref()
                    .map(short_repo_name)
                    .or_else(|| session.agent_name.clone())
                    .or_else(|| session.agent_id.clone())
                    .unwrap_or_else(|| session.id.clone());
                let branch = session.branch.clone();

                list = list.child(
                    div()
                        .id(SharedString::from(format!(
                            "cloud-row-{}-{}",
                            session.source.short_label(),
                            session.id
                        )))
                        .px_2p5()
                        .py_2()
                        .rounded_md()
                        .cursor_pointer()
                        .bg(if selected { theme::surface0() } else { theme::base() })
                        .hover(|s| s.bg(theme::surface0()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.select_session(id.clone(), source, cx);
                        }))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(div().size(px(7.)).flex_none().rounded_full().bg(dot_color))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(12.))
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(theme::text())
                                        .child(session.display_title().to_owned()),
                                )
                                .child(source_badge(session.source)),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .text_size(px(11.))
                                .text_color(theme::overlay())
                                .child(div().truncate().child(subtitle))
                                .when_some(branch, |row, b| {
                                    row.child(
                                        div().text_color(theme::subtext()).child(format!("· {b}")),
                                    )
                                }),
                        ),
                );
            }
        }

        div()
            .w(px(310.))
            .flex_none()
            .h_full()
            .border_r_1()
            .border_color(theme::surface0())
            .flex()
            .flex_col()
            .when(!self.warnings.is_empty(), |col| {
                col.child(
                    div()
                        .px_3()
                        .py_2()
                        .bg(theme::yellow().opacity(0.12))
                        .border_b_1()
                        .border_color(theme::surface0())
                        .text_size(px(11.))
                        .text_color(theme::yellow())
                        .child(self.warnings.join(" • ")),
                )
            })
            .child(list)
            .into_any_element()
    }

    fn render_create_form(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(form) = &self.create_form else {
            return div().into_any_element();
        };
        let is_cloud = form.source == SessionSource::ClaudeCodeCloud;
        let envs = if is_cloud { &self.cloud_envs } else { &self.managed_envs };
        let selected_env_label = form
            .selected_env_id
            .as_deref()
            .and_then(|id| {
                envs.iter().find(|e| e.id == id).map(|e| format!("{} ({})", e.name, e.id))
            })
            .or_else(|| form.selected_env_id.clone())
            .unwrap_or_else(|| "Auto-select environment".into());
        let selected_agent_label = form
            .selected_agent_id
            .as_deref()
            .and_then(|id| {
                self.agents.iter().find(|a| a.id == id).map(|a| format!("{} ({})", a.name, a.id))
            })
            .or_else(|| form.selected_agent_id.clone())
            .unwrap_or_else(|| "Select an agent".into());

        let view = cx.entity().downgrade();
        let env_choices: Vec<(String, String)> =
            envs.iter().map(|e| (e.id.clone(), format!("{} ({})", e.name, e.id))).collect();
        let agent_choices: Vec<(String, String)> =
            self.agents.iter().map(|a| (a.id.clone(), format!("{} ({})", a.name, a.id))).collect();

        let mut body = div()
            .id("cloud-create-form")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.form_scroll)
            .p_5()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .text_size(px(15.))
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(theme::text())
                    .child("New Cloud Session"),
            )
            .when(!self.warnings.is_empty(), |col| {
                col.child(
                    div()
                        .p_2()
                        .rounded_md()
                        .bg(theme::yellow().opacity(0.14))
                        .text_size(px(11.))
                        .text_color(theme::yellow())
                        .child(self.warnings.join(" • ")),
                )
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("create-src-cloud")
                            .small()
                            .when(is_cloud, Button::primary)
                            .when(!is_cloud, Button::ghost)
                            .label("Claude Code Cloud")
                            .disabled(!self.auth.claude_code_connected)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.set_create_source(SessionSource::ClaudeCodeCloud, cx);
                            })),
                    )
                    .child(
                        Button::new("create-src-managed")
                            .small()
                            .when(!is_cloud, Button::primary)
                            .when(is_cloud, Button::ghost)
                            .label("Managed Agents")
                            .disabled(!self.auth.managed_agents_connected)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.set_create_source(SessionSource::ManagedAgent, cx);
                            })),
                    ),
            )
            .child(field_row("Title (optional)", Input::new(&form.title).into_any_element()));

        if !is_cloud {
            let v_agents = view.clone();
            body = body.child(field_row(
                "Managed Agent",
                Button::new("create-pick-agent")
                    .small()
                    .label(selected_agent_label)
                    .dropdown_menu(move |mut menu: PopupMenu, _, _| {
                        for (id, label) in agent_choices.clone() {
                            let v = v_agents.clone();
                            menu =
                                menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| {
                                    let _ = v.update(cx, |this, cx| {
                                        if let Some(f) = &mut this.create_form {
                                            f.selected_agent_id = Some(id.clone());
                                            cx.notify();
                                        }
                                    });
                                }));
                        }
                        menu
                    })
                    .into_any_element(),
            ));
        }

        let v_envs = view.clone();
        body = body.child(field_row(
            "Environment",
            Button::new("create-pick-env")
                .small()
                .label(selected_env_label)
                .dropdown_menu(move |mut menu: PopupMenu, _, _| {
                    for (id, label) in env_choices.clone() {
                        let v = v_envs.clone();
                        menu = menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| {
                            let _ = v.update(cx, |this, cx| {
                                if let Some(f) = &mut this.create_form {
                                    f.selected_env_id = Some(id.clone());
                                    cx.notify();
                                }
                            });
                        }));
                    }
                    menu
                })
                .into_any_element(),
        ));

        body = body.child(field_row(
            "GitHub Repository URL (optional)",
            Input::new(&form.repo_url).into_any_element(),
        ));

        body = body
            .child(field_row("Branch / Revision", Input::new(&form.branch).into_any_element()))
            .child(field_row("Model (optional)", Input::new(&form.model).into_any_element()));
        if !is_cloud {
            body = body
                .child(field_row(
                    "GitHub Token (optional, for private repos / push)",
                    Input::new(&form.repo_token).into_any_element(),
                ))
                .child(field_row(
                    "Sandbox Mount Path",
                    Input::new(&form.mount_path).into_any_element(),
                ));
        }

        body = body
            .child(field_row(
                if is_cloud { "Initial Prompt" } else { "Initial Prompt (optional)" },
                div().h(px(120.)).child(Textarea::new(&form.prompt)).into_any_element(),
            ))
            .when_some(form.error.clone(), |col, err| {
                col.child(
                    div()
                        .p_2()
                        .rounded_md()
                        .bg(theme::red().opacity(0.15))
                        .text_size(px(12.))
                        .text_color(theme::red())
                        .child(err),
                )
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .pt_2()
                    .child(
                        Button::new("create-submit")
                            .primary()
                            .small()
                            .label(if self.busy { "Creating…" } else { "Create Session" })
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, _, cx| this.submit_create(cx))),
                    )
                    .child(
                        Button::new("create-cancel")
                            .ghost()
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| this.close_create_form(cx))),
                    ),
            );

        body.into_any_element()
    }

    fn render_detail(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if self.create_form.is_some() {
            return self.render_create_form(cx);
        }
        let Some(session) = self.selected_session().cloned() else {
            return div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(13.))
                .text_color(theme::overlay())
                .child("Select a cloud session to inspect and follow, or start a new one.")
                .into_any_element();
        };

        let is_cloud = session.source == SessionSource::ClaudeCodeCloud;
        let is_managed = session.source == SessionSource::ManagedAgent;
        let is_terminal = session.status.is_terminal();
        let pending = pending_tool_approvals(&self.events);
        let composer =
            (!is_terminal).then(|| self.ensure_composer(session.source, &session.id, window, cx));

        let mut header_actions = div().flex().items_center().gap_1p5().flex_wrap();
        if !is_terminal {
            header_actions = header_actions.child(
                Button::new("session-follow")
                    .xsmall()
                    .when(self.following, Button::primary)
                    .when(!self.following, Button::ghost)
                    .label(if self.following { "Following" } else { "Follow Live" })
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_following(cx))),
            );
        }
        if let Some(url) = session.web_url.clone() {
            header_actions = header_actions.child(
                Button::new("session-open-browser")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Globe)
                    .label("Open in Browser")
                    .on_click(cx.listener(move |_, event: &gpui_kit::ClickEvent, _, cx| {
                        if tempest_ui::keys::command_held(&event.modifiers()) {
                            cx.emit(ClaudeCloudEvent::OpenExternally(url.clone()));
                        } else {
                            cx.emit(ClaudeCloudEvent::OpenInBrowser(url.clone()));
                        }
                    })),
            );
        }
        if is_cloud {
            let shown = session.clone();
            header_actions = header_actions.child(
                Button::new("session-show-in-sidebar")
                    .xsmall()
                    .ghost()
                    .icon(IconName::PanelLeftOpen)
                    .label("Show in Sidebar")
                    .tooltip("List this session under its repository, like a worktree")
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(ClaudeCloudEvent::ShowInSidebar(Box::new(shown.clone())));
                    })),
            );
            let sid = session.id.clone();
            let title = session.display_title().to_owned();
            let repo_url = session.repo_url.clone();
            let branch = session.branch.clone();
            header_actions = header_actions.child(
                Button::new("session-teleport")
                    .xsmall()
                    .primary()
                    .icon(IconName::SquareTerminal)
                    .label("Teleport Here")
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(ClaudeCloudEvent::Teleport {
                            session_id: sid.clone(),
                            title: title.clone(),
                            repo_url: repo_url.clone(),
                            branch: branch.clone(),
                        });
                    })),
            );
        }
        if is_managed {
            let sid = session.id.clone();
            let title = session.display_title().to_owned();
            header_actions = header_actions.child(
                Button::new("session-ant-connect")
                    .xsmall()
                    .ghost()
                    .icon(IconName::SquareTerminal)
                    .label("Connect Terminal")
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(ClaudeCloudEvent::ConnectTerminal {
                            session_id: sid.clone(),
                            title: title.clone(),
                        });
                    })),
            );
            if session.status == SessionStatus::Running {
                header_actions = header_actions.child(
                    Button::new("session-interrupt")
                        .xsmall()
                        .ghost()
                        .icon(IconName::Square)
                        .label("Interrupt")
                        .disabled(self.busy)
                        .on_click(cx.listener(|this, _, _, cx| this.interrupt_selected(cx))),
                );
            }
        }
        if session.status != SessionStatus::Archived {
            header_actions = header_actions.child(
                Button::new("session-archive")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Trash)
                    .label("Archive")
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, _, cx| this.archive_selected(cx))),
            );
        }

        let mut meta = div()
            .flex()
            .items_center()
            .gap_2()
            .flex_wrap()
            .text_size(px(11.))
            .text_color(theme::subtext());
        meta = meta.child(session.id.clone());
        if let Some(model) = &session.model {
            meta = meta.child(format!("· {model}"));
        }
        if let Some(agent) = session.agent_name.as_deref().or(session.agent_id.as_deref()) {
            meta = meta.child(format!("· Agent: {agent}"));
        }
        if let Some(repo) = &session.repo_url {
            meta = meta.child(format!("· {}", short_repo_name(repo)));
        }
        if let Some(branch) = &session.branch {
            meta = meta.child(format!("({branch})"));
        }

        let detail_header = div()
            .flex_none()
            .px_4()
            .py_3()
            .border_b_1()
            .border_color(theme::surface0())
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(14.))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme::text())
                            .child(session.display_title().to_owned()),
                    )
                    .child(status_pill(session.status))
                    .child(source_badge(session.source)),
            )
            .child(meta)
            .child(header_actions);

        let mut timeline = div()
            .id("cloud-events-timeline")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.events_scroll)
            .p_4()
            .flex()
            .flex_col()
            .gap_2p5();

        if self.events.is_empty() {
            timeline = timeline.child(div().text_size(px(12.)).text_color(theme::overlay()).child(
                if self.loading_events { "Loading transcript…" } else { "No events yet." },
            ));
        } else {
            let weak = cx.entity().downgrade();
            let session_ctx = SessionFileContext {
                repo_url: session.repo_url.clone(),
                branch: session.branch.clone(),
                mount_path: session
                    .mount_path
                    .clone()
                    .or_else(|| self.session_mounts.get(&session.id).cloned()),
            };
            for (idx, event) in self.events.iter().enumerate() {
                timeline = timeline.child(render_event_card(
                    idx,
                    event,
                    &self.linkified_cache,
                    weak.clone(),
                    session_ctx.clone(),
                ));
            }
        }

        let mut pane = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .child(detail_header)
            .when_some(self.error.clone(), |col, err| {
                col.child(
                    div()
                        .flex_none()
                        .px_4()
                        .py_2()
                        .bg(theme::red().opacity(0.15))
                        .border_b_1()
                        .border_color(theme::surface0())
                        .text_size(px(12.))
                        .text_color(theme::red())
                        .child(err),
                )
            })
            .when_some(self.status_message.clone(), |col, msg| {
                col.child(
                    div()
                        .flex_none()
                        .px_4()
                        .py_1p5()
                        .bg(theme::blue().opacity(0.12))
                        .border_b_1()
                        .border_color(theme::surface0())
                        .text_size(px(11.))
                        .text_color(theme::blue())
                        .child(msg),
                )
            })
            .child(timeline);

        if !pending.is_empty() {
            let mut approvals = div()
                .flex_none()
                .px_4()
                .py_2p5()
                .bg(theme::yellow().opacity(0.12))
                .border_t_1()
                .border_color(theme::yellow().opacity(0.4))
                .flex()
                .flex_col()
                .gap_2();
            for item in pending {
                let allow_id = item.tool_use_id.clone();
                let deny_id = item.tool_use_id.clone();
                approvals = approvals.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_0p5()
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(theme::yellow())
                                        .child(format!("Approval needed: {}", item.tool_name)),
                                )
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(px(11.))
                                        .text_color(theme::text())
                                        .child(item.input_preview),
                                ),
                        )
                        .child(
                            Button::new(SharedString::from(format!(
                                "approve-{}",
                                item.tool_use_id
                            )))
                            .xsmall()
                            .primary()
                            .label("Allow")
                            .disabled(self.busy)
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.respond_tool_confirmation(allow_id.clone(), true, cx);
                                },
                            )),
                        )
                        .child(
                            Button::new(SharedString::from(format!("deny-{}", item.tool_use_id)))
                                .xsmall()
                                .ghost()
                                .label("Deny")
                                .disabled(self.busy)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.respond_tool_confirmation(deny_id.clone(), false, cx);
                                })),
                        ),
                );
            }
            pane = pane.child(approvals);
        }

        if let Some(composer) = composer {
            pane = pane.child(
                div()
                    .flex_none()
                    .px_4()
                    .py_3()
                    .border_t_1()
                    .border_color(theme::surface0())
                    .flex()
                    .items_end()
                    .gap_2()
                    .child(div().flex_1().h(px(64.)).child(Textarea::new(&composer)))
                    .child(
                        Button::new("cloud-send-message")
                            .primary()
                            .small()
                            .label(if self.busy { "Sending…" } else { "Send" })
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.send_composer(window, cx);
                            })),
                    ),
            );
        }

        pane.into_any_element()
    }
}

impl Render for ClaudeCloudView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let header = self.render_header(cx);
        let list = self.render_session_list(cx);
        let detail = self.render_detail(window, cx);
        div()
            .size_full()
            .bg(theme::base())
            .text_color(theme::text())
            .flex()
            .flex_col()
            .child(header)
            .child(div().flex_1().min_h_0().flex().child(list).child(detail))
    }
}

fn non_empty(s: &str) -> Option<String> {
    let trimmed = s.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn short_repo_name(url: &str) -> String {
    url.trim_end_matches('/')
        .trim_end_matches(".git")
        .split('/')
        .rev()
        .take(2)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("/")
}

fn status_from_event(event: &SessionEvent) -> Option<SessionStatus> {
    match event.raw_type.as_deref() {
        Some("session.status_running") => Some(SessionStatus::Running),
        Some("session.status_rescheduled" | "session.status_rescheduling") => {
            Some(SessionStatus::Rescheduling)
        }
        Some("session.status_idle") => {
            Some(if event.stop_reason.as_deref() == Some("requires_action") {
                SessionStatus::RequiresAction
            } else {
                SessionStatus::Idle
            })
        }
        Some("session.status_terminated" | "session.deleted") => Some(SessionStatus::Terminated),
        Some("session.error") => Some(SessionStatus::Error),
        _ => None,
    }
}

fn status_color(status: SessionStatus) -> Hsla {
    match status {
        SessionStatus::Running => theme::green(),
        SessionStatus::RequiresAction | SessionStatus::Rescheduling => theme::yellow(),
        SessionStatus::Idle => theme::blue(),
        SessionStatus::Error => theme::red(),
        SessionStatus::Archived | SessionStatus::Terminated | SessionStatus::Unknown => {
            theme::overlay()
        }
    }
}

fn status_pill(status: SessionStatus) -> AnyElement {
    let color = status_color(status);
    div()
        .px_2()
        .py_0p5()
        .rounded_full()
        .bg(color.opacity(0.15))
        .text_size(px(10.))
        .text_color(color)
        .flex()
        .items_center()
        .gap_1()
        .child(div().size(px(5.)).rounded_full().bg(color))
        .child(status.label())
        .into_any_element()
}

fn source_badge(source: SessionSource) -> AnyElement {
    let color = match source {
        SessionSource::ClaudeCodeCloud => theme::mauve(),
        SessionSource::ManagedAgent => theme::teal(),
    };
    div()
        .px_1p5()
        .py_0p5()
        .rounded_sm()
        .bg(color.opacity(0.16))
        .text_size(px(10.))
        .text_color(color)
        .child(source.short_label())
        .into_any_element()
}

fn connection_pill(label: &'static str, connected: bool) -> AnyElement {
    let color = if connected { theme::green() } else { theme::overlay() };
    div()
        .px_2()
        .py_0p5()
        .rounded_full()
        .bg(theme::mantle())
        .border_1()
        .border_color(theme::surface0())
        .flex()
        .items_center()
        .gap_1p5()
        .text_size(px(11.))
        .text_color(if connected { theme::text() } else { theme::overlay() })
        .child(div().size(px(6.)).rounded_full().bg(color))
        .child(label)
        .into_any_element()
}

fn field_row(label: &'static str, control: AnyElement) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(div().text_size(px(11.)).text_color(theme::subtext()).child(label))
        .child(control)
        .into_any_element()
}

#[derive(Clone)]
struct SessionFileContext {
    repo_url: Option<String>,
    branch: Option<String>,
    mount_path: Option<String>,
}

fn emit_cloud_chat_link(
    view: &gpui_kit::WeakEntity<ClaudeCloudView>,
    link: ChatLink,
    ctx_info: SessionFileContext,
    modifiers: gpui_kit::Modifiers,
    cx: &mut gpui_kit::App,
) {
    let _ = view.update(cx, |_, cx| match link {
        ChatLink::Web(url) => {
            if tempest_ui::keys::command_held(&modifiers) {
                cx.emit(ClaudeCloudEvent::OpenExternally(url));
            } else {
                cx.emit(ClaudeCloudEvent::OpenInBrowser(url));
            }
        }
        ChatLink::File(file) => {
            cx.emit(ClaudeCloudEvent::OpenFile {
                file,
                repo_url: ctx_info.repo_url,
                branch: ctx_info.branch,
                mount_path: ctx_info.mount_path,
                builtin_only: modifiers.alt,
            });
        }
    });
}

fn render_event_card(
    idx: usize,
    event: &SessionEvent,
    linkified_cache: &RefCell<HashMap<usize, (String, SharedString)>>,
    view: gpui_kit::WeakEntity<ClaudeCloudView>,
    session_ctx: SessionFileContext,
) -> AnyElement {
    let (label, accent, bg) = match event.kind {
        SessionEventKind::UserMessage => {
            ("You".to_owned(), theme::blue(), theme::blue().opacity(0.08))
        }
        SessionEventKind::AgentMessage => ("Claude".to_owned(), theme::text(), theme::mantle()),
        SessionEventKind::ToolUse => (
            format!("Tool: {}", event.tool_name.as_deref().unwrap_or("call")),
            theme::mauve(),
            theme::mantle(),
        ),
        SessionEventKind::ToolResult => ("Tool Result".to_owned(), theme::teal(), theme::mantle()),
        SessionEventKind::ToolConfirmation => (
            "Tool Confirmation".to_owned(),
            if event.is_error { theme::red() } else { theme::green() },
            theme::mantle(),
        ),
        SessionEventKind::StatusChange => ("Status".to_owned(), theme::overlay(), theme::base()),
        SessionEventKind::Error => ("Error".to_owned(), theme::red(), theme::red().opacity(0.1)),
        SessionEventKind::Other => (
            event.raw_type.clone().unwrap_or_else(|| "Event".into()),
            theme::overlay(),
            theme::base(),
        ),
    };

    let body: AnyElement = if event.kind == SessionEventKind::AgentMessage {
        let linked = {
            let mut cache = linkified_cache.borrow_mut();
            if let Some((raw, md)) = cache.get(&idx)
                && raw == &event.text
            {
                md.clone()
            } else {
                if cache.len() >= 256 {
                    cache.clear();
                }
                let md = SharedString::from(linkify_markdown(&event.text));
                cache.insert(idx, (event.text.clone(), md.clone()));
                md
            }
        };
        gpui_kit::component::text::TextView::markdown(
            SharedString::from(format!("cloud-event-md-{idx}")),
            linked,
        )
        .selectable(true)
        .on_link_click(move |url, click, _, cx| {
            if let Some(link) = parse_markdown_link(url.as_ref()) {
                emit_cloud_chat_link(&view, link, session_ctx.clone(), click.modifiers(), cx);
            }
        })
        .into_any_element()
    } else {
        interactive_chat_text(
            SharedString::from(format!("cloud-event-txt-{idx}")),
            event.text.clone(),
            Vec::new(),
            move |link, modifiers, _, cx| {
                emit_cloud_chat_link(&view, link, session_ctx.clone(), modifiers, cx);
            },
        )
    };

    div()
        .id(SharedString::from(format!("cloud-event-{idx}")))
        .p_2p5()
        .rounded_md()
        .bg(bg)
        .border_1()
        .border_color(theme::surface0())
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_size(px(11.))
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(accent)
                        .child(label),
                )
                .when_some(event.timestamp.clone(), |row, ts| {
                    row.child(div().text_size(px(10.)).text_color(theme::overlay()).child(ts))
                }),
        )
        .child(div().text_size(px(12.)).text_color(theme::text()).child(body))
        .into_any_element()
}
