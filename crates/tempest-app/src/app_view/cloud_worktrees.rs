//! Claude Code Cloud sessions as worktrees: listed in the sidebar under
//! their repository, opened like any other, with Claude tabs that show the
//! running session (`claude --cloud <id>`).
//!
//! There is no directory behind one, so what needs files here is refused
//! (`refused_on_cloud`). How a session is doing comes from Anthropic's API,
//! asked every few seconds: no hooks of ours run where it does. It goes to
//! the attention system under the session's worktree path, which stands in
//! for a terminal's id there.

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::Textarea;
use gpui_kit::component::menu::{DropdownMenu, PopupMenu, PopupMenuItem};
use gpui_kit::component::{Disableable, Icon, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, MouseButton, Pixels, Point, SharedString, Task, Window, anchored,
    deferred, div, px,
};
use parking_lot::Mutex;
use tempest_claude_cloud::{
    CloudEnvironment, CloudSession, CreateCloudSessionRequest, Error as CloudError, SessionSource,
    SessionStatus, claude_code_web_url,
};
use tempest_core::attention::{Activity, Subject};
use tempest_core::cloud_worktrees::{self, CloudWorktree};
use tempest_core::types::PaneTabKind;
use tempest_core::worktree::Worktree;

use super::core::AppCore;
use super::dialogs::{Dialog, DialogState, NewWorktreeFrom};
use super::{AppView, agents};
use crate::theme;

/// How often the sessions in the sidebar are asked how they are doing.
const POLL_EVERY: Duration = Duration::from_secs(15);

/// Commands that need a worktree's files, which a cloud session has not here.
const NEEDS_FILES: &[&str] = &[
    "change-review.run",
    "change-review.show-last",
    "architecture.open",
    "fan-out.start",
    "find-in-files",
    "host.forward-port",
    "new-antigravity",
    "new-claude-omlx",
    "new-codex",
    "new-codex-omlx",
    "new-pi",
    "new-pi-omlx",
    "new-vibe",
    "new-vibe-omlx",
    "new-shell",
    "open-plan",
    "open-with-monaco",
    "open-with-neovim",
    "open-workspace-claude-settings",
    "palette.files",
    "palette.recent-files",
    "pr.create",
    "pr.link",
    "pr.review",
    "replace-in-files",
    "run-pane.toggle",
    "run-script",
    "session-panel.toggle",
    "vcs-view",
    "view-pr-in-browser",
    "worktree.move-to-host",
];

const NO_FILES: &str = "Not available for a Claude Cloud session: its files are not on this Mac. Teleport it here to work on them.";

/// How a session in the sidebar was doing when last asked.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct CloudState {
    pub status: Option<SessionStatus>,
    /// Turns it was seen to finish, and how many of them the user has looked at.
    turn: u64,
    seen_turn: u64,
    /// When it last changed, and what it was called then.
    updated_at: Option<i64>,
    title: String,
    /// Why it could not be asked, the last time.
    pub error: Option<String>,
}

impl CloudState {
    fn take(&mut self, session: &CloudSession) {
        self.error = None;
        let updated = session.updated_at.as_deref().and_then(tempest_core::time::parse_iso8601);
        let title = session.title.trim();
        // A status left out, or one not known, says nothing of the turn.
        if session.status != SessionStatus::Unknown {
            let was_active = self.status.is_some_and(SessionStatus::is_active);
            // Idle both times, but not untouched: a turn began and ended
            // between the two. Being renamed touches it too.
            let turn_between = self.status == Some(SessionStatus::Idle)
                && session.status == SessionStatus::Idle
                && self.title == title
                && self.updated_at.zip(updated).is_some_and(|(before, now)| now > before);
            if (was_active && !session.status.is_active()) || turn_between {
                self.turn += 1;
            }
            self.status = Some(session.status);
        }
        self.updated_at = updated.or(self.updated_at);
        self.title = title.to_owned();
    }

    /// One whose last turn had not been looked at when Tempest quit.
    fn unseen() -> Self {
        CloudState { turn: 1, ..Default::default() }
    }

    fn is_unseen(&self) -> bool {
        self.turn != self.seen_turn
    }

    fn activity(&self) -> Option<Activity> {
        let word = match self.status? {
            SessionStatus::Running | SessionStatus::Rescheduling => "working",
            SessionStatus::RequiresAction => "blocked",
            _ => "idle",
        };
        Activity::from_report(Some(word), self.turn, self.seen_turn)
    }

    /// A few words for the sidebar.
    fn words(&self) -> &'static str {
        match (&self.error, self.status) {
            (Some(_), _) => "Out of reach",
            (None, Some(status)) => status.label(),
            (None, None) => "Cloud session",
        }
    }
}

/// The saves of `cloud-worktrees.json` asked for, by number, and the latest
/// one written.
#[derive(Default)]
pub(super) struct CloudSaves {
    asked: u64,
    written: Arc<Mutex<u64>>,
}

/// The right-click menu of a session's row.
pub(super) struct CloudMenu {
    pub position: Point<Pixels>,
    pub path: String,
}

/// Which environment a new session runs in, in the New Worktree dialog.
#[derive(Default)]
pub(super) struct CloudEnvironments {
    pub asked: bool,
    pub listed: Vec<CloudEnvironment>,
    /// None: the account's first.
    pub chosen: Option<String>,
    /// The branches on origin, by the name they have there.
    pub branches: Vec<String>,
}

/// The branches of a repository's origin, as last fetched.
fn origin_branches(repo_path: &str) -> Vec<String> {
    const ORIGIN: &str = "refs/remotes/origin/";
    let listed = std::process::Command::new("git")
        .args(["-C", repo_path, "for-each-ref", "--format=%(refname)", ORIGIN])
        .output();
    let Ok(listed) = listed else {
        return Vec::new();
    };
    String::from_utf8_lossy(&listed.stdout)
        .lines()
        .filter_map(|line| line.trim().strip_prefix(ORIGIN))
        .filter(|name| *name != "HEAD")
        .map(str::to_owned)
        .collect()
}

/// Whether the New menu offers a kind of tab in a cloud session.
pub(super) fn offered_in_cloud(kind: PaneTabKind, resume: bool) -> bool {
    matches!(kind, PaneTabKind::Claude | PaneTabKind::Browser) && !resume
}

/// What a session started with `prompt` is called when it is not named.
fn title_from_prompt(prompt: &str) -> String {
    let line = prompt.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or_default();
    if line.chars().count() <= 60 {
        return line.to_owned();
    }
    let cut: String = line.chars().take(59).collect();
    format!("{}…", cut.trim_end())
}

impl AppCore {
    /// Whether the cloud may be asked anything: always in the app, and in
    /// tests only of the fake they put in its place.
    pub(super) fn may_ask_cloud(&self) -> bool {
        self.live || !self.cloud_client.is_system_default()
    }

    /// The repository here that a cloud session is listed under.
    pub(super) fn cloud_repo_path(&self, worktree_path: &str) -> Option<String> {
        self.cloud_worktrees.find(worktree_path).map(|session| session.repo_path.clone())
    }

    pub(super) fn cloud_worktree_paths(&self) -> Vec<String> {
        self.cloud_worktrees.sessions.iter().map(CloudWorktree::worktree_path).collect()
    }

    /// Keep a session in the sidebar, under `repo_path`. Returns its
    /// worktree path; none for a session no terminal could show.
    pub(super) fn keep_cloud_session(
        &mut self,
        session: &CloudSession,
        repo_path: &str,
        name: &str,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        let title = session.title.trim();
        let path = self.cloud_worktrees.add(CloudWorktree {
            session_id: session.id.clone(),
            repo_path: repo_path.to_owned(),
            name: if title.is_empty() { name.to_owned() } else { title.to_owned() },
            title: None,
            branch: session.branch.clone(),
            created_at_ms: session
                .created_at
                .as_deref()
                .and_then(tempest_core::time::parse_iso8601)
                .or_else(|| Some(tempest_core::time::now_ms() as i64)),
            unseen: false,
        })?;
        self.cloud_states.entry(path.clone()).or_default().take(session);
        self.cloud_info_changed(&path, session);
        self.note_cloud_unseen();
        self.save_cloud_worktrees(cx);
        self.sync_attention(cx);
        cx.notify();
        Some(path)
    }

    /// What the sidebar orders worktrees by and the status bar shows.
    fn cloud_info_changed(&mut self, path: &str, session: &CloudSession) {
        let Some(kept) = self.cloud_worktrees.find(path) else {
            return;
        };
        let info = self.sidebar_info.entry(path.to_owned()).or_default();
        info.created_at_ms = kept.created_at_ms;
        info.last_modified_at_ms = session
            .updated_at
            .as_deref()
            .and_then(tempest_core::time::parse_iso8601)
            .or(info.last_modified_at_ms)
            .or(kept.created_at_ms);
        info.bookmark_name = kept.branch.clone();
    }

    pub(super) fn save_cloud_worktrees(&mut self, cx: &mut Context<Self>) {
        // Each save writes the whole file, on another thread. They are
        // numbered so that an earlier one, arriving late, does not put back
        // what a later one took out.
        self.cloud_saves.asked += 1;
        let (number, written) = (self.cloud_saves.asked, self.cloud_saves.written.clone());
        let (kept, paths) = (self.cloud_worktrees.clone(), self.paths.clone());
        cx.spawn(async move |this, cx| {
            let saved = cx
                .background_executor()
                .spawn(async move {
                    let mut written = written.lock();
                    if *written > number {
                        return Ok(());
                    }
                    kept.save(&paths).inspect(|()| *written = number)
                })
                .await;
            if let Err(error) = saved {
                let _ = this.update(cx, |this, cx| {
                    this.show_notice(format!("Could not save the cloud sessions: {error}"), cx);
                });
            }
        })
        .detach();
    }

    /// A repository was taken out of Tempest: so are its sessions. Returns
    /// their worktree paths.
    pub(super) fn forget_repo_cloud_worktrees(
        &mut self,
        repo_path: &str,
        cx: &mut Context<Self>,
    ) -> Vec<String> {
        let paths: Vec<String> = self
            .cloud_worktrees
            .of_repo(repo_path)
            .map(|session| session.worktree_path())
            .collect();
        for path in &paths {
            self.cloud_worktrees.remove(path);
            self.cloud_states.remove(path);
            self.sidebar_info.remove(path);
            self.trees.remove(path);
            if let Some(session) = &mut self.session {
                session.forget_worktree(path);
            }
        }
        if !paths.is_empty() {
            for window in &mut self.windows {
                if window.worktree.as_ref().is_some_and(|path| paths.contains(path)) {
                    window.worktree = None;
                    window.detached_tree = None;
                }
            }
            self.drop_closed_terminals(cx);
            self.save_cloud_worktrees(cx);
            self.sync_attention(cx);
        }
        paths
    }

    /// The sessions kept, as read at launch.
    pub(super) fn cloud_worktrees_loaded(&mut self, kept: cloud_worktrees::CloudWorktrees) {
        for session in &kept.sessions {
            let info = self.sidebar_info.entry(session.worktree_path()).or_default();
            info.created_at_ms = session.created_at_ms;
            info.last_modified_at_ms = session.created_at_ms;
            info.bookmark_name = session.branch.clone();
            if session.unseen {
                self.cloud_states.insert(session.worktree_path(), CloudState::unseen());
            }
        }
        self.cloud_worktrees = kept;
    }

    /// Ask how the sessions are doing, now and every few seconds.
    pub(super) fn watch_cloud_worktrees(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            while let Ok(asked) = this.update(cx, |this, cx| this.refresh_cloud_worktrees(cx)) {
                asked.await;
                cx.background_executor().timer(POLL_EVERY).await;
            }
        })
        .detach();
    }

    /// Ask how the sessions in the sidebar are doing. One that is over is
    /// not asked again.
    pub(super) fn refresh_cloud_worktrees(&mut self, cx: &mut Context<Self>) -> Task<()> {
        let wanted: Vec<(String, String)> = self
            .cloud_worktrees
            .sessions
            .iter()
            .map(|session| (session.worktree_path(), session.session_id.clone()))
            .filter(|(path, _)| {
                !self
                    .cloud_states
                    .get(path)
                    .and_then(|state| state.status)
                    .is_some_and(SessionStatus::is_terminal)
            })
            .collect();
        if wanted.is_empty() || !self.may_ask_cloud() {
            return Task::ready(());
        }
        let (client, allow_keychain) = (self.cloud_client.clone(), self.live);
        cx.spawn(async move |this, cx| {
            let answers = cx
                .background_executor()
                .spawn(async move {
                    let mut answers = Vec::new();
                    for (path, id) in wanted {
                        let answer =
                            client.get_session(SessionSource::ClaudeCodeCloud, &id, allow_keychain);
                        // With no sign-in or no network, the rest fare no better.
                        let give_up = matches!(
                            answer,
                            Err(CloudError::NotConfigured(_)
                                | CloudError::Unauthorized(_)
                                | CloudError::Network(_))
                        );
                        answers.push((path, answer));
                        if give_up {
                            break;
                        }
                    }
                    answers
                })
                .await;
            let _ = this.update(cx, |this, cx| this.apply_cloud_answers(answers, cx));
        })
    }

    fn apply_cloud_answers(
        &mut self,
        answers: Vec<(String, Result<CloudSession, CloudError>)>,
        cx: &mut Context<Self>,
    ) {
        let mut save = false;
        for (path, answer) in answers {
            // Taken out of the sidebar meanwhile.
            let Some(kept) = self.cloud_worktrees.find_mut(&path) else {
                continue;
            };
            let session = match answer {
                Ok(session) => session,
                Err(error) => {
                    self.cloud_states.entry(path).or_default().error = Some(error.to_string());
                    continue;
                }
            };
            let name = session.title.trim();
            if !name.is_empty() && kept.name != name {
                kept.name = name.to_owned();
                save = true;
            }
            if session.branch.is_some() && kept.branch != session.branch {
                kept.branch = session.branch.clone();
                save = true;
            }
            self.cloud_states.entry(path.clone()).or_default().take(&session);
            self.cloud_info_changed(&path, &session);
        }
        save |= self.note_cloud_unseen();
        if save {
            self.save_cloud_worktrees(cx);
        }
        self.sync_attention(cx);
        cx.notify();
    }

    pub(super) fn cloud_activity(&self, worktree_path: &str) -> Option<Activity> {
        self.cloud_states.get(worktree_path)?.activity()
    }

    /// What the attention system is told of the sessions.
    pub(super) fn cloud_attention(&self) -> Vec<(String, Subject, Option<Activity>)> {
        self.cloud_worktrees
            .sessions
            .iter()
            .map(|session| {
                let path = session.worktree_path();
                let subject = Subject {
                    worktree_path: path.clone(),
                    worktree_name: Some(session.label().to_owned()),
                    kind: "claude".to_owned(),
                    ..Default::default()
                };
                let activity = self.cloud_activity(&path);
                (path, subject, activity)
            })
            .collect()
    }

    /// The user is looking at these: what they finished is now seen.
    pub(super) fn mark_cloud_seen(&mut self, visible: &[String], cx: &mut Context<Self>) {
        for id in visible {
            if let Some(state) = self.cloud_states.get_mut(id) {
                state.seen_turn = state.turn;
            }
        }
        if self.note_cloud_unseen() {
            self.save_cloud_worktrees(cx);
        }
    }

    /// Note with the kept sessions which have a turn not looked at, so that
    /// it is remembered across restarts. Whether that changed any.
    fn note_cloud_unseen(&mut self) -> bool {
        let mut changed = false;
        for kept in &mut self.cloud_worktrees.sessions {
            let state = self.cloud_states.get(&kept.worktree_path());
            let unseen = state.is_some_and(CloudState::is_unseen);
            changed |= kept.unseen != unseen;
            kept.unseen = unseen;
        }
        changed
    }

    pub(super) fn set_cloud_title(&mut self, path: &str, title: &str, cx: &mut Context<Self>) {
        if let Some(kept) = self.cloud_worktrees.find_mut(path) {
            let title = title.trim();
            kept.title = (!title.is_empty()).then(|| title.to_owned());
            self.save_cloud_worktrees(cx);
            cx.notify();
        }
    }
}

impl AppView {
    /// The cloud session in front, when the selected worktree is one.
    pub(super) fn selected_cloud(&self) -> Option<&str> {
        self.selected.as_deref().filter(|path| cloud_worktrees::is_cloud_path(path))
    }

    /// Whether a command cannot be carried out for the selected worktree
    /// because it is a cloud session; says so if it cannot.
    pub(super) fn refused_on_cloud(&mut self, command_id: &str, cx: &mut Context<Self>) -> bool {
        // Refresh shares its key with the browser's Reload.
        let needs_files = NEEDS_FILES.contains(&command_id)
            || (command_id.starts_with("vcs.") && command_id != "vcs.refresh");
        if self.selected_cloud().is_none() || !needs_files {
            return false;
        }
        self.notice.set(NO_FILES.to_owned());
        cx.notify();
        true
    }

    /// Whether a tab of a kind cannot be opened in the selected worktree
    /// because it is a cloud session; says so if it cannot.
    pub(super) fn tab_refused_on_cloud(
        &mut self,
        kind: PaneTabKind,
        cx: &mut Context<Self>,
    ) -> bool {
        let fits = matches!(
            kind,
            PaneTabKind::Claude
                | PaneTabKind::Browser
                | PaneTabKind::KeymapHelp
                | PaneTabKind::MarkdownViewer
        );
        if self.selected_cloud().is_none() || fits {
            return false;
        }
        self.notice.set(NO_FILES.to_owned());
        cx.notify();
        true
    }

    // --- Starting one ---

    /// List the branches a new session could start from.
    pub(super) fn load_cloud_branches(&mut self, cx: &mut Context<Self>) {
        let Some(DialogState { id, dialog: Dialog::New { repo, .. }, .. }) = &self.dialog else {
            return;
        };
        let (dialog_id, repo_path) = (*id, repo.path.clone());
        cx.spawn(async move |this, cx| {
            let listed =
                cx.background_executor().spawn(async move { origin_branches(&repo_path) }).await;
            let _ = this.update(cx, |this, cx| {
                if let Some(DialogState { id, dialog: Dialog::New { from, .. }, .. }) =
                    &mut this.dialog
                    && *id == dialog_id
                {
                    from.cloud_environments.branches = listed;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Ask which environments a new session could run in, the first time
    /// the dialog comes to that.
    pub(super) fn load_cloud_environments(&mut self, cx: &mut Context<Self>) {
        let (client, allow_keychain, may_ask) = {
            let core = self.core.read(cx);
            (core.cloud_client.clone(), core.live, core.may_ask_cloud())
        };
        let Some(DialogState { id, dialog: Dialog::New { from, .. }, .. }) = &mut self.dialog
        else {
            return;
        };
        if from.cloud_environments.asked || !may_ask {
            return;
        }
        from.cloud_environments.asked = true;
        let dialog_id = *id;
        cx.spawn(async move |this, cx| {
            let listed = cx
                .background_executor()
                .spawn(async move {
                    client.list_environments(SessionSource::ClaudeCodeCloud, allow_keychain)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(DialogState { id, dialog: Dialog::New { from, .. }, error, .. }) =
                    &mut this.dialog
                    && *id == dialog_id
                {
                    match listed {
                        Ok(listed) => from.cloud_environments.listed = listed,
                        Err(failed) => {
                            // Asked again when the dialog comes back to this.
                            from.cloud_environments.asked = false;
                            if from.mode == super::dialogs::NewWorktreeMode::Cloud {
                                *error = Some(failed.to_string());
                            }
                        }
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// What New Worktree asks for a cloud session, below its name and branch.
    pub(super) fn render_cloud_environments(
        &self,
        from: &NewWorktreeFrom,
        busy: bool,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        // With one there is nothing to choose.
        if from.cloud_environments.listed.len() < 2 {
            return None;
        }
        let chosen = from
            .cloud_environments
            .chosen
            .as_deref()
            .unwrap_or(&from.cloud_environments.listed[0].id);
        let mut chips = div().flex().flex_wrap().items_center().gap_1p5();
        for environment in &from.cloud_environments.listed {
            let id = environment.id.clone();
            let button = Button::new(SharedString::from(format!("cloud-environment-{id}")))
                .xsmall()
                .disabled(busy)
                .label(environment.name.clone())
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(DialogState { dialog: Dialog::New { from, .. }, .. }) =
                        &mut this.dialog
                    {
                        from.cloud_environments.chosen = Some(id.clone());
                        cx.notify();
                    }
                }));
            chips = chips.child(if environment.id == chosen {
                button.primary()
            } else {
                button.outline()
            });
        }
        Some(chips.into_any_element())
    }

    pub(super) fn render_cloud_prompt(&self, from: &NewWorktreeFrom) -> AnyElement {
        div()
            .debug_selector(|| "new-worktree-cloud-prompt".to_owned())
            .h(px(88.))
            .rounded_md()
            .border_1()
            .border_color(theme::surface1())
            .overflow_hidden()
            .child(Textarea::new(&from.cloud_prompt).appearance(false).h(px(88.)))
            .into_any_element()
    }

    /// Start the cloud session the dialog asks for, and go to it.
    pub(super) fn start_cloud_worktree(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (client, allow_keychain, may_ask) = {
            let core = self.core.read(cx);
            (core.cloud_client.clone(), core.live, core.may_ask_cloud())
        };
        let Some(DialogState {
            id,
            busy,
            error,
            dialog: Dialog::New { repo, name, branch, from, .. },
            ..
        }) = &mut self.dialog
        else {
            return;
        };
        let prompt = from.cloud_prompt.read(cx).value().trim().to_owned();
        if prompt.is_empty() {
            return self.fail_dialog("Say what the session is to do", cx);
        }
        if !may_ask {
            return self.fail_dialog("Not signed in to Claude Code", cx);
        }
        let typed = name.read(cx).value().trim().to_owned();
        let title = if typed.is_empty() { title_from_prompt(&prompt) } else { typed };
        let branch = Some(branch.read(cx).value().trim().to_owned()).filter(|b| !b.is_empty());
        let environment_id = from.cloud_environments.chosen.clone();
        let (dialog_id, repo_path) = (*id, repo.path.clone());
        *busy = true;
        *error = None;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let asked_title = title.clone();
            let at = repo_path.clone();
            let started = cx
                .background_executor()
                .spawn(async move {
                    let repo_url =
                        super::claude_cloud::git_origin_github_url(&at).ok_or_else(|| {
                            "A cloud session works from GitHub: this repository has no GitHub remote named origin."
                                .to_owned()
                        })?;
                    client
                        .create_cloud_session(
                            &CreateCloudSessionRequest {
                                prompt,
                                title: Some(asked_title),
                                environment_id,
                                repo_url: Some(repo_url),
                                branch,
                                model: None,
                            },
                            allow_keychain,
                        )
                        .map_err(|error| error.to_string())
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                let ours = this.dialog.as_ref().is_some_and(|state| state.id == dialog_id);
                match started {
                    Ok(session) => {
                        let path = this.core.update(cx, |core, cx| {
                            core.keep_cloud_session(&session, &repo_path, &title, cx)
                        });
                        let Some(path) = path else {
                            if ours {
                                this.close_dialog(window, cx);
                            }
                            this.notice.set(format!(
                                "The session {} was started, but cannot be shown as a worktree. It is under Claude Cloud Sessions.",
                                session.id
                            ));
                            return cx.notify();
                        };
                        if ours {
                            this.dialog = None;
                            this.select_worktree(&path, window, cx);
                        } else {
                            // The dialog was put away meanwhile.
                            this.notice.set(format!("Started the cloud session “{title}”."));
                            cx.notify();
                        }
                    }
                    Err(error) if ours => this.fail_dialog(error, cx),
                    Err(error) => {
                        this.notice.set(format!("Could not start the cloud session: {error}"));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// Show a session that was started elsewhere in the sidebar, under the
    /// repository it works on.
    pub(super) fn show_cloud_session_in_sidebar(
        &mut self,
        session: CloudSession,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let repos: Vec<String> =
            self.core.read(cx).repos.iter().map(|repo| repo.path.clone()).collect();
        let wanted =
            session.repo_url.as_deref().and_then(super::claude_cloud::normalize_github_https_url);
        cx.spawn_in(window, async move |this, cx| {
            let found = cx
                .background_executor()
                .spawn(async move {
                    let wanted = wanted?;
                    repos.into_iter().find(|repo| {
                        super::claude_cloud::git_origin_github_url(repo)
                            .is_some_and(|url| url.eq_ignore_ascii_case(&wanted))
                    })
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                let Some(repo) = found else {
                    this.notice.set(
                        "None of your repositories is the one this session works on. Add it to Tempest first."
                            .to_owned(),
                    );
                    return cx.notify();
                };
                let path = this.core.update(cx, |core, cx| {
                    core.keep_cloud_session(&session, &repo, session.display_title(), cx)
                });
                match path {
                    Some(path) => this.select_worktree(&path, window, cx),
                    None => {
                        this.notice.set("This session cannot be shown as a worktree.".to_owned());
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    // --- What can be done with one ---

    pub(super) fn open_cloud_in_browser(
        &mut self,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(url) = cloud_worktrees::session_id_of(path).and_then(claude_code_web_url) else {
            return;
        };
        self.select_worktree(path, window, cx);
        // Open in another window, it was brought forward there instead.
        if self.selected.as_deref() == Some(path) {
            self.open_in_browser_tab(&url, window, cx);
        }
    }

    /// The session's transcript, in Claude Cloud Sessions.
    pub(super) fn open_cloud_transcript(
        &mut self,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = cloud_worktrees::session_id_of(path).map(str::to_owned) else {
            return;
        };
        self.open_claude_cloud(window, cx);
        if let Some(view) = self.claude_cloud.clone() {
            view.update(cx, |view, cx| view.select_session(id, SessionSource::ClaudeCodeCloud, cx));
        }
    }

    /// Go on with the session on this Mac, in its repository's checkout.
    pub(super) fn teleport_cloud_worktree(
        &mut self,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (target, id, title) = {
            let core = self.core.read(cx);
            let Some(kept) = core.cloud_worktrees.find(path) else {
                return;
            };
            let here: Vec<&Worktree> = core
                .worktrees
                .values()
                .flatten()
                .filter(|worktree| worktree.repo_path == kept.repo_path)
                .collect();
            let target = here
                .iter()
                .find(|worktree| worktree.path == kept.repo_path)
                .or(here.first())
                .map(|worktree| worktree.path.clone());
            (target, kept.session_id.clone(), kept.label().to_owned())
        };
        self.route_teleport_to_worktree(target, id, title, window, cx);
    }

    /// Take a session out of the sidebar. It goes on in the cloud.
    pub(super) fn remove_cloud_worktree(
        &mut self,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.core.read(cx).dirty_editors_for_worktree(path, cx).is_empty() {
            self.notice.set("Save or close the files open in it first.".to_owned());
            return cx.notify();
        }
        self.core.update(cx, |core, cx| {
            core.cloud_worktrees.remove(path);
            core.cloud_states.remove(path);
            core.save_cloud_worktrees(cx);
        });
        self.forget_remote_worktree(path, window, cx);
        self.core.update(cx, |core, cx| core.sync_attention(cx));
    }

    /// End a session, once the user has agreed, and take it out of the sidebar.
    pub(super) fn archive_cloud_worktree(
        &mut self,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (client, allow_keychain, may_ask, label) = {
            let core = self.core.read(cx);
            let Some(kept) = core.cloud_worktrees.find(path) else {
                return;
            };
            (core.cloud_client.clone(), core.live, core.may_ask_cloud(), kept.label().to_owned())
        };
        let Some(id) = cloud_worktrees::session_id_of(path).map(str::to_owned) else {
            return;
        };
        if !may_ask {
            return;
        }
        let answer = window.prompt(
            gpui_kit::PromptLevel::Warning,
            &format!("Archive “{label}”?"),
            Some("The session stops, and moves to Archived on claude.ai. What it has not pushed stays there."),
            &["Archive", "Cancel"],
            cx,
        );
        let path = path.to_owned();
        cx.spawn_in(window, async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let archived = cx
                .background_executor()
                .spawn(async move {
                    client.archive_session(SessionSource::ClaudeCodeCloud, &id, allow_keychain)
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match archived {
                Ok(_) => this.remove_cloud_worktree(&path, window, cx),
                Err(error) => {
                    this.notice.set(format!("Could not archive “{label}”: {error}"));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn rename_cloud_worktree(&mut self, path: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(kept) = self.core.read(cx).cloud_worktrees.find(path).cloned() else {
            return;
        };
        let name = if kept.name.is_empty() { kept.session_id } else { kept.name };
        // What the Rename dialog wants to know of any worktree.
        let stand_in = Worktree {
            id: path.to_owned(),
            name,
            path: path.to_owned(),
            repo_path: kept.repo_path,
            title: kept.title,
        };
        self.open_title_worktree(stand_in, window, cx);
    }

    // --- In the window ---

    /// A session's row in the sidebar, under its repository.
    pub(super) fn render_cloud_worktree(
        &self,
        session: &CloudWorktree,
        group_key: &str,
        manual_order: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let path = session.worktree_path();
        let selected = self.selected.as_deref() == Some(path.as_str());
        let (activity, state, open_in_other_window) = {
            let core = self.core.read(cx);
            (
                core.cloud_activity(&path).filter(|activity| *activity != Activity::Idle),
                core.cloud_states.get(&path).cloned().unwrap_or_default(),
                core.primary_window_for(&path).is_some_and(|w| w.id != self.window_id),
            )
        };
        let mut under = state.words().to_owned();
        if let Some(branch) = &session.branch {
            under = format!("{under} · {branch}");
        }
        let group = SharedString::from(format!("cloud-worktree-{path}"));
        let select = path.clone();
        div()
            .id(group.clone())
            .debug_selector({
                let id = session.session_id.clone();
                move || format!("cloud-worktree-{id}")
            })
            .group(group)
            .relative()
            .pl(px(26.))
            .pr_2()
            .py_1()
            .flex()
            .items_start()
            .gap_1p5()
            .rounded_md()
            .cursor_pointer()
            .when(selected, |row| {
                row.bg(theme::surface0()).child(
                    div()
                        .absolute()
                        .left_0()
                        .top_1()
                        .bottom_1()
                        .w(px(2.))
                        .rounded_r_sm()
                        .bg(theme::blue()),
                )
            })
            .hover(|style| style.bg(theme::surface0()))
            .on_click(
                cx.listener(move |this, _, window, cx| this.select_worktree(&select, window, cx)),
            )
            .on_mouse_down(MouseButton::Right, {
                let path = path.clone();
                cx.listener(move |this, event: &gpui_kit::MouseDownEvent, _, cx| {
                    this.clear_sidebar_menus();
                    this.cloud_menu =
                        Some(CloudMenu { position: event.position, path: path.clone() });
                    cx.notify();
                })
            })
            .when(manual_order, |row| {
                let dragged = super::DraggedWorktree {
                    group_key: group_key.to_owned(),
                    worktree_path: path.clone(),
                    label: session.label().to_owned(),
                };
                row.on_drag(dragged, |dragged, _, _, cx| {
                    let label = dragged.label.clone();
                    cx.new(|_| crate::terminal_view::DraggedFileLabel(label))
                })
                .when(cx.has_active_drag(), |row| {
                    row.child(self.worktree_drop_zone(&path, group_key, &path, false, cx))
                        .child(self.worktree_drop_zone(&path, group_key, &path, true, cx))
                })
            })
            .when_some(state.error.clone(), |row, error| {
                row.tooltip(move |window, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(error.clone()).build(window, cx)
                })
            })
            .child(
                div()
                    .w(px(14.))
                    .h(px(18.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(match activity {
                        Some(activity) => {
                            div().size(px(7.)).rounded_full().bg(agents::activity_color(activity))
                        }
                        None => div()
                            .size(px(7.))
                            .rounded_full()
                            .border_1()
                            .border_color(theme::surface1()),
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .h(px(18.))
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_size(px(13.))
                            .text_color(if selected { theme::text() } else { theme::subtext1() })
                            .child(div().flex_1().truncate().child(session.label().to_owned()))
                            .when(open_in_other_window, |row| {
                                row.child(
                                    Icon::new(IconName::ExternalLink)
                                        .with_size(px(10.))
                                        .text_color(theme::overlay()),
                                )
                            }),
                    )
                    .child(
                        div()
                            .h(px(16.))
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_size(px(11.))
                            .text_color(theme::overlay())
                            .child(Icon::new(IconName::Cloud).with_size(px(10.)))
                            .child(div().truncate().child(under)),
                    ),
            )
            .into_any_element()
    }

    pub(super) fn render_cloud_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        type Act = fn(&mut AppView, &str, &mut Window, &mut Context<AppView>);
        let menu = self.cloud_menu.as_ref()?;
        let (muted, branch) = {
            let core = self.core.read(cx);
            (
                core.is_worktree_muted(&menu.path),
                core.cloud_worktrees.find(&menu.path).and_then(|s| s.branch.clone()),
            )
        };
        let is_hidden = self.is_worktree_hidden(&menu.path, cx);
        let item = |id: &'static str,
                    label: &'static str,
                    danger: bool,
                    act: Act,
                    cx: &mut Context<Self>| {
            let path = menu.path.clone();
            div()
                .id(id)
                .debug_selector(move || id.to_owned())
                .px_3()
                .py_1p5()
                .text_size(px(12.))
                .cursor_pointer()
                .when(danger, |item| item.text_color(theme::red()))
                .hover(|style| style.bg(theme::surface1()))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.cloud_menu = None;
                    cx.notify();
                    act(this, &path, window, cx);
                }))
                .child(label)
        };
        let line = || div().h(px(1.)).mx_2().my_1().bg(theme::surface1());
        let mut list = div()
            .min_w(px(180.))
            .py_1()
            .rounded_lg()
            .border_1()
            .border_color(theme::surface1())
            .bg(theme::surface0())
            .shadow_xl()
            .occlude()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.cloud_menu = None;
                cx.notify();
            }))
            .child(item(
                "cloud-menu-browser",
                "Open in Browser",
                false,
                Self::open_cloud_in_browser,
                cx,
            ))
            .child(item(
                "cloud-menu-transcript",
                "Show Transcript",
                false,
                Self::open_cloud_transcript,
                cx,
            ))
            .child(item(
                "cloud-menu-teleport",
                "Teleport Here",
                false,
                Self::teleport_cloud_worktree,
                cx,
            ));
        if let Some(branch) = branch {
            list = list.child(
                div()
                    .id("cloud-menu-copy-branch")
                    .debug_selector(|| "cloud-menu-copy-branch".to_owned())
                    .px_3()
                    .py_1p5()
                    .text_size(px(12.))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme::surface1()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.cloud_menu = None;
                        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(branch.clone()));
                        cx.notify();
                    }))
                    .child("Copy Branch Name"),
            );
        }
        let hide_target = menu.path.clone();
        list = list
            .child(
                div()
                    .id("cloud-menu-hide")
                    .debug_selector(|| "cloud-menu-hide".to_owned())
                    .px_3()
                    .py_1p5()
                    .text_size(px(12.))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme::surface1()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.cloud_menu = None;
                        this.set_worktree_hidden(&hide_target, !is_hidden, cx);
                    }))
                    .child(if is_hidden { "Show in Sidebar" } else { "Hide in Sidebar" }),
            )
            .child(item(
                "cloud-menu-mute",
                if muted { "Unmute Notifications" } else { "Mute Notifications" },
                false,
                |this, path, _, cx| {
                    this.core.update(cx, |core, cx| core.toggle_worktree_muted(path, cx))
                },
                cx,
            ))
            .child(line())
            .child(item("cloud-menu-rename", "Rename…", false, Self::rename_cloud_worktree, cx))
            .child(item(
                "cloud-menu-remove",
                "Remove from Sidebar",
                false,
                Self::remove_cloud_worktree,
                cx,
            ))
            .child(line())
            .child(item("cloud-menu-archive", "Archive…", true, Self::archive_cloud_worktree, cx));
        Some(
            deferred(anchored().position(menu.position).child(list))
                .with_priority(2)
                .into_any_element(),
        )
    }

    /// The bar above the panes of a cloud session.
    pub(super) fn render_cloud_toolbar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let path = self.selected_cloud()?.to_owned();
        let (label, state) = {
            let core = self.core.read(cx);
            (
                core.cloud_worktrees.find(&path)?.label().to_owned(),
                core.cloud_states.get(&path).cloned().unwrap_or_default(),
            )
        };
        let view = cx.entity().downgrade();
        let menu_of = |split: bool| {
            let view = view.clone();
            move |mut menu: PopupMenu, _: &mut Window, _: &mut Context<PopupMenu>| {
                for (label, kind) in
                    [("Claude", PaneTabKind::Claude), ("Browser", PaneTabKind::Browser)]
                {
                    let view = view.clone();
                    menu = menu.item(
                        PopupMenuItem::new(label)
                            .icon(Icon::new(super::chrome::tab_icon(kind)))
                            .on_click(move |_, window, cx| {
                                let view = view.clone();
                                // After the menu has closed and given focus back.
                                window.defer(cx, move |window, cx| {
                                    let _ = view.update(cx, |this, cx| {
                                        this.open_tab_of_kind(kind, false, split, window, cx)
                                    });
                                });
                            }),
                    );
                }
                menu
            }
        };
        let tool = |id: &'static str, icon: IconName, label: &'static str| {
            Button::new(id).ghost().xsmall().icon(icon).label(label)
        };
        let (browser, transcript, teleport) = (path.clone(), path.clone(), path.clone());
        Some(
            div()
                .debug_selector(|| "cloud-toolbar".to_owned())
                .h(px(30.))
                .w_full()
                .flex_none()
                .px_3()
                .flex()
                .items_center()
                .gap_3()
                .bg(theme::mantle())
                .border_b_1()
                .border_color(theme::surface0())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .min_w_0()
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .truncate()
                                .child(label),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_none()
                                .items_center()
                                .gap_1()
                                .text_size(px(11.))
                                .text_color(theme::overlay())
                                .child(Icon::new(IconName::Cloud).with_size(px(11.)))
                                .child(state.words()),
                        ),
                )
                .child(div().flex_1())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(
                            tool("toolbar-new", IconName::Plus, "New")
                                .dropdown_caret(true)
                                .dropdown_menu(menu_of(false)),
                        )
                        .child(
                            tool("toolbar-split", IconName::Columns2, "Split")
                                .dropdown_caret(true)
                                .dropdown_menu(menu_of(true)),
                        )
                        .child(
                            tool("cloud-toolbar-browser", IconName::Globe, "Open in Browser")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_cloud_in_browser(&browser, window, cx)
                                })),
                        )
                        .child(
                            tool("cloud-toolbar-transcript", IconName::Cloud, "Transcript")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_cloud_transcript(&transcript, window, cx)
                                })),
                        )
                        .child(
                            tool(
                                "cloud-toolbar-teleport",
                                IconName::SquareTerminal,
                                "Teleport Here",
                            )
                            .tooltip("Continue this session on this Mac")
                            .on_click(cx.listener(
                                move |this, _, window, cx| {
                                    this.teleport_cloud_worktree(&teleport, window, cx)
                                },
                            )),
                        ),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use gpui_kit::{Entity, TestAppContext, VisualTestContext};
    use tempest_claude_cloud::fake::FakeAnthropicServer;

    use super::super::dialogs::NewWorktreeMode;
    use super::super::test_support::{Scratch, app_on_repo, eventually, git};
    use super::*;

    /// The app with a fake cloud, and a `claude` that only writes down what
    /// it was asked: a real one would attach to a session.
    fn app_with_cloud(
        cx: &mut TestAppContext,
    ) -> (Scratch, FakeAnthropicServer, Entity<AppView>, &mut VisualTestContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let server = FakeAnthropicServer::start();
        let claude = scratch.config.join("claude");
        let asked = scratch.config.join("asked");
        std::fs::write(
            &claude,
            format!("#!/bin/sh\necho \"$PWD $@\" >> '{}'\nread _line\n", asked.display()),
        )
        .unwrap();
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.cloud_client = server.client();
                core.config.claude_path = Some(claude.to_string_lossy().into_owned());
            });
        });
        (scratch, server, view, cx)
    }

    fn add_origin(scratch: &Scratch) {
        git(&scratch.repo, &["remote", "add", "origin", "git@github.com:acme/tempest.git"]);
    }

    /// A session as the API would give it.
    fn session(status: SessionStatus) -> CloudSession {
        let client = FakeAnthropicServer::start().client();
        let mut session =
            client.get_session(SessionSource::ClaudeCodeCloud, "session_01cloud", false).unwrap();
        session.status = status;
        session
    }

    fn start(scratch: &Scratch, view: &Entity<AppView>, cx: &mut VisualTestContext, prompt: &str) {
        view.update_in(cx, |app, window, cx| {
            let repo_id = app.core.read(cx).repos[0].id.clone();
            app.open_new_worktree(&repo_id, window, cx);
            app.set_new_worktree_mode(NewWorktreeMode::Cloud, window, cx);
            let Some(DialogState { dialog: Dialog::New { from, .. }, .. }) = &app.dialog else {
                panic!("no dialog");
            };
            let input = from.cloud_prompt.clone();
            input.update(cx, |input, cx| input.set_value(prompt, window, cx));
            app.submit_dialog(window, cx);
        });
        let _ = scratch;
    }

    #[gpui_kit::test]
    fn a_session_is_started_as_a_worktree_and_taken_away(cx: &mut TestAppContext) {
        let (scratch, _server, view, cx) = app_with_cloud(cx);
        add_origin(&scratch);
        start(&scratch, &view, cx, "Fix the login\nand its tests");
        eventually(cx, "the session is selected", |cx| {
            view.read_with(cx, |app, _| app.selected_cloud().is_some())
        });
        let path = view.read_with(cx, |app, cx| {
            let path = app.selected_cloud().unwrap().to_owned();
            assert!(app.dialog.is_none());
            let core = app.core.read(cx);
            let kept = core.cloud_worktrees.find(&path).unwrap();
            assert_eq!(kept.label(), "Fix the login");
            assert_eq!(kept.repo_path, scratch.worktree);
            let pane = app.current_pane(cx).unwrap();
            assert_eq!(pane.tabs.len(), 1);
            assert_eq!(pane.tabs[0].kind, PaneTabKind::Claude);
            path
        });
        let id = cloud_worktrees::session_id_of(&path).unwrap().to_owned();

        // It is listed, and its tab attaches to it from the repository here.
        eventually(cx, "claude is asked for the session", |cx| {
            cx.refresh().ok();
            std::fs::read_to_string(scratch.config.join("asked"))
                .is_ok_and(|asked| asked.trim() == format!("{} --cloud {id}", scratch.worktree))
        });
        let row: &'static str = Box::leak(format!("cloud-worktree-{id}").into_boxed_str());
        assert!(cx.debug_bounds(row).is_some(), "no row in the sidebar");
        assert!(cx.debug_bounds("cloud-toolbar").is_some(), "no toolbar");
        eventually(cx, "it is saved", |_| {
            cloud_worktrees::CloudWorktrees::load(&tempest_core::config::Paths::new(
                &scratch.config,
            ))
            .find(&path)
            .is_some()
        });

        // What needs its files is refused.
        for command in ["new-shell", "vcs-view", "palette.files", "run-script", "vcs.stage-hunk"] {
            view.update_in(cx, |app, window, cx| {
                app.notice.clear();
                app.run_command(command, window, cx);
                assert_eq!(app.notice.as_deref(), Some(NO_FILES), "{command}");
                assert_eq!(app.current_pane(cx).unwrap().tabs.len(), 1, "{command}");
                assert!(app.vcs_mode.is_empty(), "{command}");
            });
        }
        // A second Claude tab is not.
        view.update_in(cx, |app, window, cx| app.run_command("new-claude", window, cx));
        view.read_with(cx, |app, cx| assert_eq!(app.current_pane(cx).unwrap().tabs.len(), 2));

        view.update_in(cx, |app, window, cx| app.remove_cloud_worktree(&path, window, cx));
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            assert_eq!(app.selected.as_deref(), Some(scratch.worktree.as_str()));
            let core = app.core.read(cx);
            assert!(core.cloud_worktrees.sessions.is_empty());
            assert!(!core.trees.contains_key(&path));
        });
    }

    #[gpui_kit::test]
    fn a_session_needs_a_prompt_and_a_github_remote(cx: &mut TestAppContext) {
        let (scratch, _server, view, cx) = app_with_cloud(cx);
        start(&scratch, &view, cx, "  ");
        view.update(cx, |app, _| {
            let error = app.dialog.as_ref().unwrap().error.clone().unwrap();
            assert!(error.contains("what the session is to do"), "{error}");
        });
        start(&scratch, &view, cx, "Fix the login");
        eventually(cx, "the dialog says why not", |cx| {
            view.read_with(cx, |app, _| {
                app.dialog
                    .as_ref()
                    .and_then(|state| state.error.as_deref())
                    .is_some_and(|error| error.contains("no GitHub remote"))
            })
        });
        view.read_with(cx, |app, cx| {
            assert!(!app.dialog.as_ref().unwrap().busy);
            assert!(app.core.read(cx).cloud_worktrees.sessions.is_empty());
        });
    }

    #[gpui_kit::test]
    fn a_session_started_elsewhere_is_shown_under_its_repository(cx: &mut TestAppContext) {
        let (scratch, _server, view, cx) = app_with_cloud(cx);
        let show = |view: &Entity<AppView>, cx: &mut VisualTestContext| {
            view.update_in(cx, |app, window, cx| app.open_claude_cloud(window, cx));
            let overlay = view.read_with(cx, |app, _| app.claude_cloud.clone().unwrap());
            overlay.update(cx, |_, cx| {
                cx.emit(tempest_panels::claude_cloud_view::ClaudeCloudEvent::ShowInSidebar(
                    Box::new(session(SessionStatus::Idle)),
                ));
            });
        };
        show(&view, cx);
        eventually(cx, "it says there is no such repository", |cx| {
            view.read_with(cx, |app, cx| {
                app.notice
                    .clone_text()
                    .or_else(|| app.core.read(cx).notice.clone_text())
                    .is_some_and(|notice| notice.contains("None of your repositories"))
            })
        });

        add_origin(&scratch);
        show(&view, cx);
        eventually(cx, "the session is selected", |cx| {
            view.read_with(cx, |app, _| {
                app.selected.as_deref() == Some("claude-cloud://session_01cloud")
            })
        });
        view.read_with(cx, |app, _| assert!(app.claude_cloud.is_none()));
    }

    #[gpui_kit::test]
    fn a_session_that_finishes_is_unseen_until_looked_at(cx: &mut TestAppContext) {
        let (scratch, _server, view, cx) = app_with_cloud(cx);
        let path = view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.keep_cloud_session(&session(SessionStatus::Idle), &scratch.worktree, "Fix", cx)
                    .unwrap()
            })
        });
        let heard = |status, cx: &mut VisualTestContext| {
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, cx| {
                    core.apply_cloud_answers(vec![(path.clone(), Ok(session(status)))], cx);
                    core.worktree_activity(&path)
                })
            })
        };
        assert_eq!(heard(SessionStatus::Idle, cx), Some(Activity::Idle));
        assert_eq!(heard(SessionStatus::Running, cx), Some(Activity::Working));
        assert_eq!(heard(SessionStatus::RequiresAction, cx), Some(Activity::NeedsInput));
        assert_eq!(heard(SessionStatus::Idle, cx), Some(Activity::DoneUnseen));
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.mark_cloud_seen(std::slice::from_ref(&path), cx);
                assert_eq!(core.worktree_activity(&path), Some(Activity::Idle));
            });
        });
        // Out of reach, it keeps what was last known.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                let failed = Err(CloudError::Network("offline".into()));
                core.apply_cloud_answers(vec![(path.clone(), failed)], cx);
                assert_eq!(core.worktree_activity(&path), Some(Activity::Idle));
                assert_eq!(core.cloud_states[&path].words(), "Out of reach");
            });
        });
        // A poll asks the cloud itself.
        let polled = view
            .update(cx, |app, cx| app.core.update(cx, |core, cx| core.refresh_cloud_worktrees(cx)));
        polled.detach();
        eventually(cx, "the cloud has answered", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).worktree_activity(&path) == Some(Activity::Working)
            })
        });
    }

    #[test]
    fn a_turn_is_counted_when_it_ends_and_not_when_nothing_is_known() {
        let at = |status, minute: u32| {
            let mut session = session(status);
            session.updated_at = Some(format!("2026-12-06T21:{minute:02}:00Z"));
            session
        };
        let mut state = CloudState::default();
        state.take(&at(SessionStatus::Running, 1));
        // No status in the answer.
        state.take(&at(SessionStatus::Unknown, 1));
        assert_eq!(state.activity(), Some(Activity::Working));
        state.take(&at(SessionStatus::Idle, 2));
        assert_eq!(state.turn, 1);
        // Untouched since.
        state.take(&at(SessionStatus::Idle, 2));
        assert_eq!(state.turn, 1);
        // A turn between two looks.
        state.take(&at(SessionStatus::Idle, 3));
        assert_eq!(state.turn, 2);
        // Renamed.
        let mut renamed = at(SessionStatus::Idle, 4);
        renamed.title = "Another name".into();
        state.take(&renamed);
        assert_eq!(state.turn, 2);
    }

    #[test]
    fn a_turn_not_looked_at_is_remembered() {
        let mut state = CloudState::unseen();
        assert!(state.is_unseen());
        state.take(&session(SessionStatus::Idle));
        assert_eq!(state.activity(), Some(Activity::DoneUnseen));
    }

    #[gpui_kit::test]
    fn the_branches_offered_are_those_of_origin(cx: &mut TestAppContext) {
        let (scratch, _server, _view, _cx) = app_with_cloud(cx);
        for name in ["origin/main", "origin/fix/login", "upstream/topic"] {
            git(&scratch.repo, &["update-ref", &format!("refs/remotes/{name}"), "HEAD"]);
        }
        assert_eq!(origin_branches(&scratch.worktree), ["fix/login", "main"]);
    }

    #[gpui_kit::test]
    fn a_notification_leads_to_the_claude_tab(cx: &mut TestAppContext) {
        let (scratch, _server, view, cx) = app_with_cloud(cx);
        add_origin(&scratch);
        start(&scratch, &view, cx, "Fix the login");
        eventually(cx, "the session is selected", |cx| {
            view.read_with(cx, |app, _| app.selected_cloud().is_some())
        });
        let selected_kind = |view: &Entity<AppView>, cx: &mut VisualTestContext| {
            view.read_with(cx, |app, cx| {
                app.current_pane(cx).and_then(|pane| pane.selected_tab()).map(|tab| tab.kind)
            })
        };
        let path = view.read_with(cx, |app, _| app.selected.clone().unwrap());
        view.update_in(cx, |app, window, cx| {
            app.open_tab_of_kind(PaneTabKind::KeymapHelp, false, false, window, cx);
        });
        assert_eq!(selected_kind(&view, cx), Some(PaneTabKind::KeymapHelp));
        view.update_in(cx, |app, window, cx| {
            app.select_worktree(&scratch.worktree, window, cx);
            app.focus_request = Some(path.clone());
            cx.notify();
        });
        eventually(cx, "its Claude tab is in front", |cx| {
            view.read_with(cx, |app, _| app.selected.as_deref() == Some(path.as_str()))
                && selected_kind(&view, cx) == Some(PaneTabKind::Claude)
        });
    }

    #[gpui_kit::test]
    fn removing_a_repository_ends_what_shows_its_sessions(cx: &mut TestAppContext) {
        let (scratch, _server, view, cx) = app_with_cloud(cx);
        add_origin(&scratch);
        start(&scratch, &view, cx, "Fix the login");
        eventually(cx, "the session is selected", |cx| {
            view.read_with(cx, |app, _| app.selected_cloud().is_some())
        });
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                assert!(
                    core.tab_terminals.iter().any(|(path, _)| path.starts_with("claude-cloud:"))
                );
                assert_eq!(core.forget_repo_cloud_worktrees(&scratch.worktree, cx).len(), 1);
                assert!(
                    !core.tab_terminals.iter().any(|(path, _)| path.starts_with("claude-cloud:"))
                );
                assert!(core.cloud_worktrees.sessions.is_empty());
            });
            app.selected = None;
        });
    }

    #[gpui_kit::test]
    fn a_session_is_renamed_here(cx: &mut TestAppContext) {
        let (scratch, _server, view, cx) = app_with_cloud(cx);
        view.update_in(cx, |app, window, cx| {
            let path = app.core.update(cx, |core, cx| {
                core.keep_cloud_session(&session(SessionStatus::Idle), &scratch.worktree, "", cx)
                    .unwrap()
            });
            app.rename_cloud_worktree(&path, window, cx);
            let Some(DialogState { dialog: Dialog::Title { title, .. }, .. }) = &app.dialog else {
                panic!("no dialog");
            };
            let input = title.clone();
            input.update(cx, |input, cx| input.set_value("Auth", window, cx));
            app.submit_dialog(window, cx);
            assert!(app.dialog.is_none());
            let core = app.core.read(cx);
            assert_eq!(core.cloud_worktrees.find(&path).unwrap().label(), "Auth");
        });
    }

    #[test]
    fn a_title_is_the_first_line_of_the_prompt() {
        assert_eq!(title_from_prompt("\n  Fix it \nplease"), "Fix it");
        let long = title_from_prompt(&"word ".repeat(40));
        assert!(long.chars().count() <= 60 && long.ends_with('…'), "{long}");
    }
}
